//! Gov `EndBlocker` (`x/gov/abci.go`).

use celestia_proto::cosmos::gov::v1::{Proposal, ProposalStatus};
use sdk::event::event;
use sdk::time::add_duration;
use sdk::{Context, Result};

use crate::keeper::{self, MsgRouter};
use crate::tally::tally;
use crate::{ACTIVE_QUEUE_PREFIX, INACTIVE_QUEUE_PREFIX, get_params, queue_key, set_proposal};

/// Loads and interface-unpacks a queued proposal. Encoding failures retain
/// the decoded proposal so the caller can fail it like Go.
fn load(
    ctx: &mut Context<'_>,
    id: u64,
) -> Result<std::result::Result<Proposal, (Proposal, String)>> {
    match ctx.get(crate::STORE_KEY, &{
        let mut k = vec![crate::PROPOSALS_PREFIX];
        k.extend_from_slice(&id.to_be_bytes());
        k
    })? {
        None => Err(keeper::must_get_proposal(ctx, id)
            .err()
            .unwrap_or_else(|| sdk::error::internal("proposal vanished"))),
        Some(b) => {
            let proposal = match <Proposal as prost::Message>::decode(b.as_slice()) {
                Ok(proposal) => proposal,
                Err(e) => {
                    return Ok(Err((
                        Proposal::default(),
                        format!("collections: encoding error: {e}"),
                    )));
                }
            };
            let v9 = sdk::version::release(0).v9_registry();
            match txdecode::scoped_v9(v9, || txdecode::unpack_cosmos_tx_msgs(&proposal.messages)) {
                Ok(()) => Ok(Ok(proposal)),
                Err(txdecode::GoFail::Err(msg)) => Ok(Err((
                    proposal,
                    format!("collections: encoding error: value decode: {msg}"),
                ))),
                Err(txdecode::GoFail::Panic(msg)) => Err(sdk::error::go_panic(msg)),
            }
        }
    }
}

/// `failUnsupportedProposal`.
fn fail_unsupported(
    ctx: &mut Context<'_>,
    mut p: Proposal,
    id: u64,
    msg: &str,
    active: bool,
) -> Result<()> {
    p.id = id;
    p.status = ProposalStatus::Failed as i32;
    p.failed_reason = format!("proposal failed because it cannot be processed by gov: {msg}");
    p.messages.clear();
    set_proposal(ctx, &p)?;
    keeper::refund_and_delete_deposits(ctx, id)?;
    ctx.events.emit(event(
        if active {
            "active_proposal"
        } else {
            "inactive_proposal"
        },
        [
            ("proposal_id", id.to_string()),
            ("proposal_result", "proposal_failed".to_owned()),
        ],
    ));
    Ok(())
}

/// Whether the context executes app version 12 or later.
fn is_v12(ctx: &Context<'_>) -> bool {
    let v = ctx.consensus_params.version.as_ref().map_or(0, |v| v.app);
    sdk::version::is_v12(sdk::version::executing(v))
}

/// `EndBlocker`.
#[expect(
    clippy::too_many_lines,
    reason = "mirrors the gov EndBlocker: one loop per proposal queue"
)]
pub fn end_block(ctx: &mut Context<'_>, router: &dyn MsgRouter) -> Result<()> {
    let now = ctx.header.time;

    for (_, id) in crate::expired_queue_entries(ctx, INACTIVE_QUEUE_PREFIX, &now)? {
        let proposal = match load(ctx, id)? {
            Ok(p) => p,
            Err((proposal, msg)) => {
                fail_unsupported(ctx, proposal, id, &msg, false)?;
                keeper::delete_proposal(ctx, id)?;
                continue;
            }
        };
        keeper::delete_proposal(ctx, proposal.id)?;
        let params = get_params(ctx)?;
        if params.burn_proposal_deposit_prevote {
            keeper::delete_and_burn_deposits(ctx, proposal.id)?;
        } else {
            keeper::refund_and_delete_deposits(ctx, proposal.id)?;
        }
        ctx.events.emit(event(
            "inactive_proposal",
            [
                ("proposal_id", proposal.id.to_string()),
                ("proposal_result", "proposal_dropped".to_owned()),
            ],
        ));
    }

    for (_, id) in crate::expired_queue_entries(ctx, ACTIVE_QUEUE_PREFIX, &now)? {
        let mut proposal = match load(ctx, id)? {
            Ok(p) => p,
            Err((proposal, msg)) => {
                let end = proposal.voting_end_time.unwrap_or_default();
                fail_unsupported(ctx, proposal, id, &msg, true)?;
                ctx.delete(crate::STORE_KEY, &queue_key(ACTIVE_QUEUE_PREFIX, &end, id))?;
                continue;
            }
        };
        let t = tally(ctx, &proposal)?;
        if !proposal.expedited || t.passes {
            if t.burn_deposits {
                keeper::delete_and_burn_deposits(ctx, proposal.id)?;
            } else {
                keeper::refund_and_delete_deposits(ctx, proposal.id)?;
            }
        }
        let end = proposal.voting_end_time.unwrap_or_default();
        ctx.delete(
            crate::STORE_KEY,
            &queue_key(ACTIVE_QUEUE_PREFIX, &end, proposal.id),
        )?;

        let (tag, log);
        if t.passes {
            let cp = ctx.branch();
            let mut failure = None;
            // Whether the failure is a panic that x/gov itself recovered
            // from a nil handler, outside the app's router.
            let mut nil_handler = false;
            for (idx, msg) in proposal.messages.iter().enumerate() {
                // `keeper.Router().Handler(msg)` is nil for a message
                // without a route, and `safeExecuteHandler` calls it
                // without a check. `MsgSubmitProposal` refuses such a
                // message; a proposal from a genesis file can hold one.
                let executed = sdk::error::recover(|| {
                    if !router.has_handler(&msg.type_url) {
                        nil_handler = true;
                        return Err(sdk::error::go_panic(
                            "runtime error: invalid memory address or nil pointer dereference",
                        ));
                    }
                    router.handle(ctx, msg)
                });
                if let Err(mut e) = executed {
                    // safeExecuteHandler: a recovered panic becomes
                    // `fmt.Errorf("handling x/gov proposal msg [%s]
                    // PANICKED: %v", msg, r)`.
                    if e.is_panic() {
                        e.log = format!(
                            "handling x/gov proposal msg [{}] PANICKED: {}",
                            router.msg_text(msg),
                            e.log
                        );
                    }
                    failure = Some((idx, msg.type_url.clone(), e));
                    break;
                }
            }
            match failure {
                None => {
                    ctx.write(cp);
                    proposal.status = ProposalStatus::Passed as i32;
                    tag = "proposal_passed";
                    log = "passed".to_owned();
                }
                Some((idx, url, mut e)) => {
                    ctx.discard(cp);
                    // celestia-app v12 `govMsgRouter`: only the codespace
                    // and code of the error (a panic is `ErrPanic`). It
                    // gives x/gov a nil handler as is (`govMsgHandler`),
                    // so that panic keeps its text.
                    if is_v12(ctx) && !nil_handler {
                        e.log = format!(
                            "proposal message failed: codespace {}, code {}",
                            e.codespace, e.code
                        );
                    }
                    proposal.status = ProposalStatus::Failed as i32;
                    proposal.failed_reason.clone_from(&e.log);
                    tag = "proposal_failed";
                    log = format!(
                        "passed, but msg {idx} ({url}) failed on execution: {}",
                        e.log
                    );
                }
            }
        } else if proposal.expedited {
            proposal.expedited = false;
            let params = get_params(ctx)?;
            let start = proposal.voting_start_time.unwrap_or_default();
            let end = add_duration(&start, &params.voting_period.unwrap_or_default());
            proposal.voting_end_time = Some(end);
            crate::insert_queue(ctx, ACTIVE_QUEUE_PREFIX, &end, proposal.id)?;
            tag = "expedited_proposal_rejected";
            log = "expedited proposal converted to regular".to_owned();
        } else {
            proposal.status = ProposalStatus::Rejected as i32;
            "proposal did not get enough votes to pass".clone_into(&mut proposal.failed_reason);
            tag = "proposal_rejected";
            log = "rejected".to_owned();
        }
        proposal.final_tally_result = Some(t.result);
        set_proposal(ctx, &proposal)?;
        ctx.events.emit(event(
            "active_proposal",
            [
                ("proposal_id", proposal.id.to_string()),
                ("proposal_result", tag.to_owned()),
                ("proposal_log", log),
            ],
        ));
    }
    Ok(())
}
