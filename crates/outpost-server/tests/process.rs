use outpost_core::models::Settings;
use outpost_server::process::{OUTPUT_LIMIT, run};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

fn command(script: &str) -> (&'static str, Vec<String>) {
    #[cfg(windows)]
    {
        (
            "powershell.exe",
            vec![
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                script.into(),
            ],
        )
    }
    #[cfg(unix)]
    {
        ("sh", vec!["-c".into(), script.into()])
    }
}

#[tokio::test]
async fn output_is_bounded_while_both_streams_are_drained() {
    let tmp = tempfile::tempdir().unwrap();
    #[cfg(windows)]
    let script = "[Console]::Out.Write(('x' * 1100000)); [Console]::Error.Write(('y' * 1100000))";
    #[cfg(unix)]
    let script = "head -c 1100000 /dev/zero; head -c 1100000 /dev/zero >&2";
    let (program, args) = command(script);
    let output = run(
        tmp.path(),
        program,
        &args,
        &Settings::default(),
        &[],
        Duration::from_secs(15),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(output.code, 0);
    assert!(output.truncated);
    assert_eq!(output.stdout.len(), OUTPUT_LIMIT);
    assert_eq!(output.stderr.len(), OUTPUT_LIMIT);
}

#[tokio::test]
async fn timeout_and_cancellation_stop_commands_promptly() {
    let tmp = tempfile::tempdir().unwrap();
    #[cfg(windows)]
    let script = "Start-Sleep -Seconds 30";
    #[cfg(unix)]
    let script = "sleep 30";
    let (program, args) = command(script);
    let start = Instant::now();
    let error = run(
        tmp.path(),
        program,
        &args,
        &Settings::default(),
        &[],
        Duration::from_millis(150),
        CancellationToken::new(),
    )
    .await
    .err()
    .unwrap();
    assert!(error.0.to_string().contains("timed out"));
    assert!(start.elapsed() < Duration::from_secs(5));
    let token = CancellationToken::new();
    token.cancel();
    let error = run(
        tmp.path(),
        program,
        &args,
        &Settings::default(),
        &[],
        Duration::from_secs(30),
        token,
    )
    .await
    .err()
    .unwrap();
    assert!(error.0.to_string().contains("cancelled"));
}
