use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The updater prewarms a staged release with `<exe> --version`; the app must
/// print the version banner and exit promptly instead of opening a window.
#[test]
fn version_flag_prints_banner_and_exits_without_window() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_nullpunkt"))
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn nullpunkt --version");

    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        match child.try_wait().expect("poll nullpunkt --version") {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("nullpunkt --version did not exit within 10 s");
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    };

    assert!(status.success(), "nullpunkt --version exited with {status}");

    let mut raw = String::new();
    child
        .stdout
        .take()
        .expect("piped stdout")
        .read_to_string(&mut raw)
        .expect("read --version stdout");
    let expected = format!("nullpunkt {} (stable)", env!("CARGO_PKG_VERSION"));
    assert_eq!(raw.trim(), expected);
}
