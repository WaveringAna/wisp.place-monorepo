use firehose_service::{process_env, supervisor::supervisor_main};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    wisp_runtime::init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = supervisor_main(&process_env(), &args).await;
    // Exits without waiting for the pending read of stdin.
    std::process::exit(code);
}
