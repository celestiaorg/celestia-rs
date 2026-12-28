/// A missing override costs Has. An explicitly disabled denomination
/// costs Has and Get, including the key but no value bytes. No later
/// denomination is read after the first refusal.
#[test]
fn send_settings_keep_the_metered_store_order() -> sdk::Result<()> {
    use super::{STORE_KEY, msgs::is_send_enabled_coins, set_params, set_send_enabled};
    use celestia_proto::cosmos::bank::v1beta1::Params;
    use sdk::coins::{Coin as BankCoin, Coins};

    let mut ms = sdk::MultiStore::new();
    ms.mount(STORE_KEY, sdk::Kind::Iavl).unwrap();
    let mut ctx = sdk::Context::new(&mut ms, sdk::Header::default(), sdk::ExecMode::Finalize);
    set_params(
        &mut ctx,
        Params {
            default_send_enabled: true,
            ..Params::default()
        },
    )?;
    set_send_enabled(&mut ctx, "ubb", false)?;
    let before = ctx.gas.consumed();
    is_send_enabled_coins(&mut ctx, &Coins::new())?;
    assert_eq!(ctx.gas.consumed(), before);
    let coins = Coins::sanitized(["uaa", "ubb", "ucc"].map(|d| BankCoin::new(d, 1)).to_vec())?;
    let result = is_send_enabled_coins(&mut ctx, &coins);
    assert!(result.is_err_and(|e| e.code == 5 && e.log.starts_with("ubb ")));
    // Read parameters (1,009), Has twice (2,000), Get (1,012).
    assert_eq!(ctx.gas.consumed() - before, 4_021);
    set_send_enabled(&mut ctx, "ubb", true)?;
    is_send_enabled_coins(&mut ctx, &coins)?;
    Ok(())
}
