pub mod http;
pub mod process;
pub mod realtime;
#[cfg(target_os = "linux")]
pub mod wire;

use std::time::Duration;
use tokio::{net::TcpListener, time::timeout};

const WAIT: Duration = Duration::from_secs(12);
const PROMPT: &str = "C3_PRIVATE_prompt";

pub async fn bounded<F: Future>(work: F) -> F::Output {
    timeout(WAIT, work).await.expect("loopback deadline")
}

pub async fn listen() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").await.unwrap()
}

fn redacted(text: &str) {
    assert!(
        !text.to_ascii_uppercase().contains("C3_PRIVATE"),
        "synthetic canary escaped"
    );
    assert!(!text.contains("you have control"), "misleading takeover");
}
