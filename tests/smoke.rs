use std::process::Command;

#[test]
fn bootstrap_executable_exits_successfully() {
    let status = Command::new(env!("CARGO_BIN_EXE_pi-routines"))
        .env_clear()
        .status()
        .expect("run the bootstrap executable");
    assert!(status.success(), "unexpected exit status: {status}");
}
