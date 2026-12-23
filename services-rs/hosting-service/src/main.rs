// The release build computes the layout of the full Hyper service future here.
#![recursion_limit = "256"]

use std::process::ExitCode;

fn main() -> ExitCode {
    let env = std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .collect();
    let started = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(Into::into)
        .and_then(|runtime| {
            let finished = runtime.block_on(hosting_service::run(env));
            // A blocked disk call must not hold up an exit that has already drained.
            runtime.shutdown_background();
            finished
        });
    match started {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // Before or without a logger, and configuration errors name variables, not values.
            eprintln!("[hosting-service] {error:#}");
            ExitCode::FAILURE
        }
    }
}
