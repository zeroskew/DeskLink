//! Windows' "run as administrator" has no use here.

/// "Nothing more to gain": the daemon then never tries to elevate.
pub fn is_elevated() -> bool {
    true
}

pub fn run_elevated(_program: &str, _args: &[String], _wait: bool) -> Result<Option<u32>, String> {
    Err("not available on Linux".into())
}
