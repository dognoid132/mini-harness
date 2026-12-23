mod cache;
mod environment;
mod policy;
mod process;
mod runtime;
mod toolchain;

#[cfg(test)]
mod tests;

pub(crate) use runtime::ExecRuntime;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExecRequest {
    cmd: String,
    workdir: Option<String>,
}

#[derive(serde::Serialize)]
pub(crate) struct ExecOutput {
    pub(crate) exit_code: Option<i32>,
    signal: Option<i32>,
    stdout: String,
    stderr: String,
    truncated: bool,
}
