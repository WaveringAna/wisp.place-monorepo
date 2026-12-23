use firehose_service::{process_env, watchdog::watchdog_main};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = watchdog_main(&process_env(), &args).await;
    // Exits without waiting for the pending read of stdin.
    std::process::exit(code);
}
