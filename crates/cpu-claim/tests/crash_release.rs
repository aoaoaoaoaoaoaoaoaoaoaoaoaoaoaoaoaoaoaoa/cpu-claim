use std::{
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use libmcp_testkit::TestCell;
use {clap as _, fs2 as _, libmcp as _, rmcp as _, schemars as _, serde as _, serde_json as _};
use {thiserror as _, tokio as _};

struct ChildOwner(Option<Child>);

impl ChildOwner {
    fn kill_and_wait(&mut self) -> std::io::Result<()> {
        if let Some(mut child) = self.0.take() {
            child.kill()?;
            let _status = child.wait()?;
        }
        Ok(())
    }
}

impl Drop for ChildOwner {
    fn drop(&mut self) {
        if let Some(child) = self.0.as_mut() {
            drop(child.kill());
            drop(child.wait());
        }
    }
}

// A PID-based lease can survive PID reuse or stale metadata. This witness kills
// the holder without cleanup and requires the kernel lock itself to release.
#[test]
fn process_death_releases_the_priority_claim() -> Result<(), Box<dyn std::error::Error>> {
    let cell = TestCell::new("cpu-claim-crash-")?;
    let runtime = cell.path().join("runtime");
    let binary = env!("CARGO_BIN_EXE_cpu-claim");
    let child = Command::new(binary)
        .args(["hold", "--purpose", "crash-release witness"])
        .env("CPU_CLAIM_RUNTIME_DIR", &runtime)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let mut child = ChildOwner(Some(child));

    let deadline = Instant::now() + Duration::from_secs(3);
    while !probe(binary, &runtime)? {
        if Instant::now() >= deadline {
            return Err("claim holder did not acquire the kernel lock".into());
        }
        thread::sleep(Duration::from_millis(10));
    }

    child.kill_and_wait()?;
    assert!(!probe(binary, &runtime)?);
    Ok(())
}

fn probe(binary: &str, runtime: &std::path::Path) -> std::io::Result<bool> {
    Command::new(binary)
        .arg("probe")
        .env("CPU_CLAIM_RUNTIME_DIR", runtime)
        .status()
        .map(|status| status.success())
}
