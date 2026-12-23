use firehose_service::{firehose_main, process_env};

#[tokio::main]
async fn main() {
    let env = process_env();
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let code = if args.first().is_some_and(|command| command == "repair-site") {
        args.remove(0);
        firehose_service::repair_main(env, args).await
    } else {
        firehose_main(env, args).await
    };
    // After a forced drain, work may still be running that must not outlive this call.
    std::process::exit(code);
}
