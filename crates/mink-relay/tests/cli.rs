use std::process::Command;

#[test]
fn relay_cli_reports_version_and_help() {
    let bin = env!("CARGO_BIN_EXE_mink-relay");
    for flag in ["-V", "--version"] {
        let out = Command::new(bin).arg(flag).output().unwrap();
        assert!(out.status.success(), "{flag} failed");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            stdout.trim(),
            format!("mink-relay {}", env!("CARGO_PKG_VERSION"))
        );
    }

    let help = Command::new(bin).arg("--help").output().unwrap();
    assert!(help.status.success());
    let stdout = String::from_utf8_lossy(&help.stdout);
    assert!(stdout.contains("--version"));
}
