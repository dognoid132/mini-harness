use std::{
    ffi::{OsStr, OsString},
    fs::{File, Metadata},
    io::{self, Read, Write},
    os::unix::fs::MetadataExt,
    path::Path,
    sync::Arc,
};

use rustix::fs::{self, AtFlags, Mode, OFlags};
use serde::Deserialize;
use similar::TextDiff;
use tokio_util::sync::CancellationToken;

use super::{
    APPLY_PATCH, JsonSchema, Tool, ToolExecutionContext, ToolFuture, ToolOutput,
    workspace::{DIRECTORY, Workspace, relative_components},
};
use crate::{
    HarnessError, Result,
    model::{ToolCall, ToolDefinition},
};

const FILE_BYTES: usize = 128 * 1024;
const DIFF_BYTES: usize = 16 * 1024;
pub(super) struct ApplyPatch {
    pub(super) workspace: Arc<Workspace>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    path: String,
    old_text: String,
    new_text: String,
}

impl Tool for ApplyPatch {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: APPLY_PATCH.to_owned(),
            description: "Edit one existing UTF-8 workspace file. old_text must match exactly once (include enough surrounding text for uniqueness); replace it with new_text. Returns a unified diff. Read the file before editing.".to_owned(),
            parameters: JsonSchema::object(
                [("path", JsonSchema::String), ("old_text", JsonSchema::String), ("new_text", JsonSchema::String)],
                &["path", "old_text", "new_text"],
            ),
        }
    }

    fn execute<'a>(
        &'a self,
        call: &'a ToolCall,
        context: &'a ToolExecutionContext,
    ) -> ToolFuture<'a> {
        Box::pin(async move {
            match self.run(&call.arguments, context).await {
                Ok(text) => ToolOutput {
                    text,
                    is_error: false,
                },
                Err(error) => ToolOutput::error(error),
            }
        })
    }
}

impl ApplyPatch {
    async fn run(&self, arguments: &str, context: &ToolExecutionContext) -> Result<String> {
        let args: Arguments = serde_json::from_str(arguments).map_err(io::Error::other)?;
        let workspace = Arc::clone(&self.workspace);
        let cancellation = context.cancellation().clone();
        let (closed, wait_closed) = tokio::sync::oneshot::channel();
        context.register_cleanup(async move {
            wait_closed
                .await
                .map_err(|_| HarnessError::ToolCleanup("patch worker stopped".to_owned()))
        })?;
        tokio::task::spawn_blocking(move || {
            let result = apply(&workspace, args, &cancellation);
            let _ = closed.send(());
            result
        })
        .await?
        .map_err(Into::into)
    }
}

fn apply(
    workspace: &Workspace,
    args: Arguments,
    cancellation: &CancellationToken,
) -> io::Result<String> {
    if args.path.chars().any(char::is_control)
        || args.old_text.is_empty()
        || args.old_text == args.new_text
    {
        return Err(io::Error::other(
            "expected a plain file path and a nonempty, changed old_text",
        ));
    }
    if args.old_text.len() > DIFF_BYTES || args.new_text.len() > DIFF_BYTES {
        return Err(io::Error::other("replacement is too large"));
    }
    let path = relative_components(Path::new(&args.path))?;
    let (name, directories) = path
        .split_last()
        .ok_or_else(|| io::Error::other("missing file name"))?;
    if path
        .iter()
        .any(|name| *name == ".git" || *name == ".mini-harness")
    {
        return Err(io::Error::other(
            "repository and harness metadata are protected",
        ));
    }
    check_cancelled(cancellation)?;
    let parent = open_parent(workspace, directories)?;
    let (original, metadata) = read_file(&parent, name)?;
    let index = original
        .find(&args.old_text)
        .ok_or_else(|| io::Error::other("old_text does not match the file"))?;
    let first_char_bytes = args
        .old_text
        .chars()
        .next()
        .expect("old_text was checked")
        .len_utf8();
    if original[index + first_char_bytes..].contains(&args.old_text) {
        return Err(io::Error::other("old_text matches more than once"));
    }
    let mut edited = original.clone();
    edited.replace_range(index..index + args.old_text.len(), &args.new_text);
    if edited.len() > FILE_BYTES {
        return Err(io::Error::other("edited file is too large"));
    }
    let path_label: std::path::PathBuf = path.iter().collect();
    let diff = TextDiff::configure()
        .timeout(std::time::Duration::from_millis(250))
        .diff_lines(&original, &edited)
        .unified_diff()
        .header(
            &format!("a/{}", path_label.display()),
            &format!("b/{}", path_label.display()),
        )
        .to_string();
    if diff.len() > DIFF_BYTES {
        return Err(io::Error::other("patch diff is too large"));
    }

    let (mut temporary, mut file) = TemporaryFile::create(&parent)?;
    file.write_all(edited.as_bytes())?;
    fs::fchmod(&file, Mode::from_raw_mode((metadata.mode() & 0o777) as _))?;
    file.sync_all()?;
    let current_parent = open_parent(workspace, directories)?;
    let (current, current_metadata) = read_file(&current_parent, name)?;
    if !same_inode(&parent.metadata()?, &current_parent.metadata()?)
        || !same_inode(&metadata, &current_metadata)
        || metadata.mode() != current_metadata.mode()
        || original != current
    {
        return Err(io::Error::other("patch target changed before commit"));
    }
    check_cancelled(cancellation)?;
    fs::renameat(&parent, &temporary.name, &parent, *name)?;
    temporary.committed = true;
    parent.sync_all().map_err(|error| {
        io::Error::other(format!(
            "patch was applied, but directory sync failed: {error}"
        ))
    })?;
    Ok(diff)
}

fn open_parent(workspace: &Workspace, path: &[&OsStr]) -> io::Result<File> {
    let current_root = File::from(fs::open(&workspace.root, DIRECTORY, Mode::empty())?);
    if !same_inode(&workspace.directory.metadata()?, &current_root.metadata()?) {
        return Err(io::Error::other("workspace directory changed"));
    }
    let mut directory = workspace.directory.try_clone()?;
    for name in path {
        directory = File::from(fs::openat(&directory, *name, DIRECTORY, Mode::empty())?);
    }
    Ok(directory)
}

fn read_file(directory: &File, name: &OsStr) -> io::Result<(String, Metadata)> {
    let file = File::from(fs::openat(
        directory,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 || metadata.len() > FILE_BYTES as u64 {
        return Err(io::Error::other(
            "target must be a small regular file with one link",
        ));
    }
    let mut text = String::new();
    file.take(FILE_BYTES as u64 + 1).read_to_string(&mut text)?;
    if text.len() > FILE_BYTES || text.contains('\0') {
        return Err(io::Error::other("target must be a small UTF-8 text file"));
    }
    Ok((text, metadata))
}

fn same_inode(first: &Metadata, second: &Metadata) -> bool {
    first.ino() == second.ino() && first.dev() == second.dev()
}

fn check_cancelled(cancellation: &CancellationToken) -> io::Result<()> {
    if cancellation.is_cancelled() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "patch cancelled before commit",
        ));
    }
    Ok(())
}

struct TemporaryFile<'a> {
    directory: &'a File,
    name: OsString,
    committed: bool,
}

impl<'a> TemporaryFile<'a> {
    fn create(directory: &'a File) -> io::Result<(Self, File)> {
        let name = OsString::from(format!(".mini-harness-patch-{}", uuid::Uuid::now_v7()));
        let file = File::from(fs::openat(
            directory,
            &name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?);
        Ok((
            Self {
                directory,
                name,
                committed: false,
            },
            file,
        ))
    }
}

impl Drop for TemporaryFile<'_> {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::unlinkat(self.directory, &self.name, AtFlags::empty());
        }
    }
}
