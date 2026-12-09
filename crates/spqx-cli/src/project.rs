//! Renderer-independent project operations; never resolve a model or initialize global config.
use crate::CommonOpts;
use anyhow::Result;
use clap::{Args, Subcommand};
use serde_json::{json, Value};
use spqx_project::{Command as Edit, Error, Mutation, Store, TakeMetadata};
use std::{io::Read, path::PathBuf};

#[derive(Debug, Args)]
pub struct ProjectArgs {
    #[command(subcommand)]
    command: ProjectCommand,
}
#[derive(Debug, Args)]
struct Intent {
    /// Revision returned by inspect; stale changes fail without writing.
    #[arg(long)]
    revision: u64,
    /// Stable caller-chosen ID for one intent; reuse only to recover that same intent.
    #[arg(long)]
    request_id: String,
}
#[derive(Debug, Subcommand)]
enum ProjectCommand {
    /// Create a new private project directory; never overwrite an existing one.
    Create {
        directory: PathBuf,
        #[arg(long, default_value = "Untitled speech")]
        title: String,
    },
    /// Inspect without creating config, lock files or models.
    Inspect { directory: PathBuf },
    /// Validate and preview one operation without changing any files.
    Plan {
        directory: PathBuf,
        #[arg(long)]
        operation: String,
    },
    /// Apply a revision-guarded JSON edit through the shared project mechanism.
    Apply {
        directory: PathBuf,
        #[command(flatten)]
        intent: Intent,
        #[arg(long)]
        operation: String,
    },
    /// Undo one retained edit; revisions remain monotonic.
    Undo {
        directory: PathBuf,
        #[command(flatten)]
        intent: Intent,
    },
    /// Redo one retained edit.
    Redo {
        directory: PathBuf,
        #[command(flatten)]
        intent: Intent,
    },
    /// Attach completed mono24kPCM16WAV with its exact intended text/voice metadata.
    ImportTake {
        directory: PathBuf,
        #[command(flatten)]
        intent: Intent,
        #[arg(long)]
        audio: PathBuf,
        #[arg(long)]
        metadata: String,
    },
    /// Render the actual arrangement to a NEW WAV; existing output is never replaced.
    Export {
        directory: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    /// Print versioned project and command schemas; no files or models are opened.
    Schema,
}
pub fn run(args: ProjectArgs, common: &CommonOpts) -> Result<()> {
    match execute(args.command) {
        Ok(value) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({"version":1,"ok":true,"value":value}))?
            );
            Ok(())
        }
        Err(error) => {
            if common.json {
                println!("{}", json!({"version":1,"ok":false,"error":error}));
            }
            Err(error.into())
        }
    }
}
fn execute(command: ProjectCommand) -> spqx_project::Result<Value> {
    match command {
        ProjectCommand::Create { directory, title } => {
            value(Store::create(directory, title)?.inspect()?)
        }
        ProjectCommand::Inspect { directory } => value(Store::at(directory).inspect()?),
        ProjectCommand::Plan {
            directory,
            operation,
        } => value(Store::at(directory).plan(&parse::<Edit>(&operation)?)?),
        ProjectCommand::Apply {
            directory,
            intent,
            operation,
        } => mutate(
            directory,
            intent,
            Mutation::Apply {
                command: parse(&operation)?,
            },
        ),
        ProjectCommand::Undo { directory, intent } => mutate(directory, intent, Mutation::Undo),
        ProjectCommand::Redo { directory, intent } => mutate(directory, intent, Mutation::Redo),
        ProjectCommand::ImportTake {
            directory,
            intent,
            audio,
            metadata,
        } => {
            let data = read_audio(&audio)?;
            let metadata: TakeMetadata = parse(&metadata)?;
            value(Store::at(directory).import_take(
                intent.revision,
                &intent.request_id,
                metadata,
                &data,
            )?)
        }
        ProjectCommand::Export { directory, out } => {
            let export = Store::at(directory).export()?;
            export.write_new(&out)?;
            Ok(
                json!({"path":out,"frames":export.frames,"sampleRate":spqx_project::RATE,"peak":export.peak,"normalized":export.normalized}),
            )
        }
        ProjectCommand::Schema => Ok(
            json!({"project":spqx_project::project_schema(),"command":spqx_project::command_schema()}),
        ),
    }
}
fn parse<T: serde::de::DeserializeOwned>(input: &str) -> spqx_project::Result<T> {
    if input.len() > 128 * 1024 {
        return Err(Error {
            code: "INPUT_LIMIT",
            message: "JSON argument exceeds128KiB".into(),
        });
    }
    serde_json::from_str(input).map_err(Error::from)
}
fn value<T: serde::Serialize>(value: T) -> spqx_project::Result<Value> {
    serde_json::to_value(value).map_err(Error::from)
}
fn mutate(directory: PathBuf, intent: Intent, operation: Mutation) -> spqx_project::Result<Value> {
    value(Store::at(directory).mutate(intent.revision, &intent.request_id, operation)?)
}
fn read_audio(path: &std::path::Path) -> spqx_project::Result<Vec<u8>> {
    const LIMIT: u64 = 32 * 1024 * 1024;
    let file = std::fs::File::open(path)?;
    if file.metadata()?.len() > LIMIT {
        return Err(Error {
            code: "INPUT_LIMIT",
            message: "Take audio exceeds32MiB".into(),
        });
    }
    let mut bytes = vec![];
    file.take(LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
        return Err(Error {
            code: "INPUT_LIMIT",
            message: "Take audio grew beyond32MiB".into(),
        });
    }
    Ok(bytes)
}
