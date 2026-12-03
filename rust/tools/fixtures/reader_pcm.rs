//! Test companion. Only the generated-input test places this beside a copied GUI.
use std::{
    env,
    os::windows::process::CommandExt,
    process::{Command, exit},
};

fn main() {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let mut cmd = if args.first().is_some_and(|arg| arg == "live") {
        let mut cmd = Command::new(env::var_os("READER_TEST_PYTHON").expect("fixture Python"));
        cmd.args(["-I", "-B"])
            .arg(env::var_os("READER_TEST_SCRIPT").expect("fixture script"))
            .arg("--feed");
        cmd
    } else {
        Command::new(env::var_os("READER_TEST_WORKER").expect("packaged worker"))
    };
    let status = cmd
        .args(args)
        .creation_flags(0x08000000)
        .status()
        .expect("run fixture child");
    exit(status.code().unwrap_or(1));
}
