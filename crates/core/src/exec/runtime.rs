use std::{io, path::Path, sync::Arc, time::Duration};

use super::{
    ExecOutput, ExecRequest,
    environment::{self, BuildEnvironment},
    policy::ExecPolicy,
    process,
};
use crate::{
    ExecProfile, ExecSettings, HarnessError, Result, sandbox::SandboxManager,
    tools::ToolExecutionContext,
};

pub(crate) struct ExecRuntime {
    policy: ExecPolicy,
    sandbox: SandboxManager,
    build: Option<Arc<BuildEnvironment>>,
    command_timeout: Option<Duration>,
}

impl ExecRuntime {
    pub(crate) fn new(root: &Path, settings: &ExecSettings) -> Result<Self> {
        let profile = settings.effective_profile();
        let policy = ExecPolicy::new(root, profile);
        let build = match profile {
            ExecProfile::ReadOnly => None,
            ExecProfile::Build => Some(Arc::new(BuildEnvironment::new(root)?)),
        };
        let sandbox = SandboxManager::new(policy.permissions(build.as_deref())?)?;
        Ok(Self {
            policy,
            sandbox,
            build,
            command_timeout: settings.command_timeout,
        })
    }

    pub(crate) fn is_build(&self) -> bool {
        self.build.is_some()
    }

    pub(crate) fn command_timeout(&self) -> Option<Duration> {
        self.command_timeout
    }

    pub(crate) async fn execute(
        &self,
        request: ExecRequest,
        context: &ToolExecutionContext,
    ) -> Result<ExecOutput> {
        let prepared = self.policy.authorize(request)?;
        if let Some(build) = self.build.as_ref().filter(|b| !b.ready()) {
            let build = Arc::clone(build);
            // Dropping a blocking task does not stop filesystem IO. Keep the same
            // cleanup barrier as the process owner when the first call times out.
            let (done, closed) = tokio::sync::oneshot::channel();
            context.register_cleanup(async move {
                closed
                    .await
                    .map_err(|_| HarnessError::ToolCleanup("cache preparation stopped".into()))
            })?;
            tokio::task::spawn_blocking(move || {
                let result = build.seed_cache();
                let _ = done.send(());
                result
            })
            .await?
            .map_err(io::Error::other)?;
        }
        let (mut command, tag) = self.sandbox.transform(&prepared.cmd, &prepared.workdir)?;
        environment::apply(&mut command, self.build.as_deref());
        process::execute(command, tag, context).await
    }
}
