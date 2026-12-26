use std::process::ExitCode;

fn main() -> ExitCode {
    if std::env::args_os().nth(1).as_deref() == Some(splinterm_mcp::code::RUNNER.as_ref()) {
        return splinterm_mcp::code::child();
    }
    serve()
}

#[tokio::main]
async fn serve() -> ExitCode {
    if splinterm_mcp::run_stdio().await.is_ok() {
        ExitCode::SUCCESS
    } else {
        eprintln!("splinterm-mcp: bounded stdio service failed");
        // Tokio's stdin helper owns a blocking read thread that cannot be
        // cancelled while the peer keeps stdin open. The service and request
        // tokens are already cancelled; do not hang during runtime shutdown.
        std::process::exit(1);
    }
}
