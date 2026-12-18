//! Debug-print selected recorded exchanges: `peek <scenario> <index>...`.
#![expect(
    clippy::print_stdout,
    reason = "printing the exchanges is the point of this example"
)]
fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let ex = devnet_conformance::load_exchanges(&args[1])?;
    for i in &args[2..] {
        let i: usize = i.parse()?;
        println!("#{i} {:#?}", ex[i]);
    }
    Ok(())
}
