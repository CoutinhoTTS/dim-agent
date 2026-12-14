use crate::{
    Result,
    args::{Action, Options},
    migration_command::with_migration,
    sanitize::safe_line,
};
use dim_migration::Outcome;
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub(crate) struct Command {
    export: PathBuf,
    cwd: PathBuf,
}

const USAGE: &str = "Use import openwebui EXPORT WORKSPACE";

pub(crate) fn parse(args: &mut impl Iterator<Item = String>) -> Result<Action> {
    match args.next().as_deref() {
        Some("--help" | "-h") => return Ok(Action::Help),
        Some(dim_import_openwebui::SOURCE) => (),
        _ => return Err(USAGE.into()),
    }
    let export = args.next().ok_or(USAGE)?.into();
    let cwd = args.next().ok_or(USAGE)?.into();
    Ok(Action::Import(Command { export, cwd }))
}

pub(crate) async fn run(root: &rutis::Ctx, options: &Options, command: &Command) -> Result<i32> {
    if !command.cwd.is_absolute() || !command.cwd.is_dir() {
        return Err("The workspace must be an absolute path to an existing directory".into());
    }
    let cwd = command.cwd.canonicalize()?;
    let cwd = cwd
        .to_str()
        .ok_or("The workspace path must be valid UTF-8")?;
    let export = std::fs::read_to_string(&command.export)?;
    let transcripts = dim_import_openwebui::parse_export(&export, cwd)
        .map_err(|error| safe_line(&error.to_string()))?;
    let outcomes = with_migration(root, options, async |service| {
        Ok(service.import_transcripts(transcripts).await?)
    })
    .await?;
    let mut code = 0;
    for (id, outcome) in outcomes {
        if !matches!(outcome, Outcome::Imported | Outcome::AlreadyImported) {
            code = 2;
        }
        println!("{}\t{outcome:?}", safe_line(&id));
    }
    Ok(code)
}
