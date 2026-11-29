//! `dimcode settings ...`: the operator's surface over the declared Settings
//! sources through the App Server's `settings.sources`, `settings.read` and
//! `settings.update` methods (cli-commands.md "Settings documents", #2235
//! PR 2). User scope only; the daemon owns validation, and every write is a
//! compare-and-swap of the whole document.
//!
//! A native user scope import reads `<home>/<source>.json` once and never
//! syncs the file again; `settings.sources` does not expose the registered
//! file name, so the dead-file warning checks the file of the conventional
//! name every built-in source uses.
use crate::{Result, args::Options, client::Client, management::editor};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{IsTerminal, Read};

#[derive(Clone, Debug)]
pub enum Command {
    List,
    Get { source: String },
    Edit { source: String },
    Set { source: String, path: String },
    Reset { source: String },
}

/// The empty parameters of `settings.sources`.
#[derive(Serialize)]
struct SourcesRequest {}

/// `settings.read` and `settings.update` take `{source, scope, ...}`; the
/// CLI manages the user scope only.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
enum Scope {
    User,
}

/// A `settings.read` request.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReadRequest {
    source: String,
    scope: Scope,
}

/// A `settings.update` request: the whole document under the revision it
/// was read at.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UpdateRequest {
    source: String,
    scope: Scope,
    expected_revision: String,
    document: Value,
}

/// The `settings.sources` reply.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SourcesReply {
    sources: Vec<SourceListing>,
}

/// One declared source in the `settings.sources` reply.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SourceListing {
    source: String,
    schema: Value,
}

/// The `settings.read` and `settings.update` reply: the stored document,
/// whose missing members the server fills with their schema defaults.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SettingsDocument {
    revision: String,
    document: Value,
}

pub async fn run(client: &mut Client, options: &Options, command: Command) -> Result<i32> {
    let methods = ["settings.sources", "settings.read", "settings.update"];
    if !client.supports(&methods) {
        return Err("This daemon does not provide settings management".into());
    }
    match command {
        Command::List => list(client, options).await,
        Command::Get { source } => get(client, options, &source).await,
        Command::Edit { source } => edit(client, options, &source).await,
        Command::Set { source, path } => set(client, options, &source, &path).await,
        Command::Reset { source } => reset(client, options, &source).await,
    }
}

/// The parameters of one typed request, plain data whose serialization
/// cannot fail.
fn params(request: impl Serialize) -> Value {
    serde_json::to_value(request).expect("a settings request is plain data")
}

async fn read(client: &mut Client, options: &Options, source: &str) -> Result<SettingsDocument> {
    let snapshot: SettingsDocument = client
        .typed(
            "settings.read",
            params(ReadRequest {
                source: source.to_owned(),
                scope: Scope::User,
            }),
        )
        .await?;
    warn_dead_file(options, source, &snapshot);
    Ok(snapshot)
}

/// `<home>/<source>.json` is the file a native user scope import reads once
/// and never syncs again. It is a dead file only for a client of the local
/// daemon serving the native store: a remote endpoint's files are not this
/// machine's, and any other profile keeps the file live.
fn warn_dead_file(options: &Options, source: &str, snapshot: &SettingsDocument) {
    if options.endpoint.is_some() || !snapshot.revision.starts_with("native:user/") {
        return;
    }
    if !source
        .bytes()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'_')
    {
        return;
    }
    let file = options.home.join(format!("{source}.json"));
    if file.is_file() {
        eprintln!(
            "{} is no longer read: the first import moved this document into the settings store; \
             edit it with dimcode settings edit {source} or delete the file",
            file.display()
        );
    }
}

/// Fills missing members that have a `default`, through `properties` only:
/// the rule the server's fill applies to every document it stores, so the
/// client computes the default document and detects no-change writes with
/// the same result.
fn fill(schema: &Value, value: &mut Value) {
    let (Some(properties), Value::Object(members)) =
        (schema.get("properties").and_then(Value::as_object), value)
    else {
        return;
    };
    for (name, property) in properties {
        if let Some(default) = property.get("default")
            && !members.contains_key(name)
        {
            members.insert(name.clone(), default.clone());
        }
        if let Some(member) = members.get_mut(name) {
            fill(property, member);
        }
    }
}

/// The document the source holds when the user never wrote one: every
/// schema default filled, as the server fills them.
fn default_document(schema: &Value) -> Value {
    let mut document = json!({});
    fill(schema, &mut document);
    document
}

/// Whether `document` says exactly what the filled form of `candidate` says,
/// so writing a document that only omits defaults is no change.
fn unchanged(schema: &Value, candidate: &Value, document: &Value) -> bool {
    let mut candidate = candidate.clone();
    fill(schema, &mut candidate);
    &candidate == document
}

async fn declarations(client: &mut Client) -> Result<Vec<SourceListing>> {
    let reply: SourcesReply = client
        .typed("settings.sources", params(SourcesRequest {}))
        .await?;
    Ok(reply.sources)
}

/// The one source `name` declares, or the unknown-source refusal before the
/// document is read.
async fn declaration(client: &mut Client, source: &str) -> Result<SourceListing> {
    declarations(client)
        .await?
        .into_iter()
        .find(|listing| listing.source == source)
        .ok_or_else(|| format!("unknown settings source: {source}").into())
}

async fn list(client: &mut Client, options: &Options) -> Result<i32> {
    let sources = declarations(client).await?;
    if sources.is_empty() {
        eprintln!("No settings source is registered.");
        return Ok(0);
    }
    for listing in sources {
        let snapshot = read(client, options, &listing.source).await?;
        let state = if snapshot.document == default_document(&listing.schema) {
            "at defaults"
        } else {
            "custom"
        };
        println!("{}\t{}", listing.source, state);
    }
    Ok(0)
}

async fn get(client: &mut Client, options: &Options, source: &str) -> Result<i32> {
    let snapshot = read(client, options, source).await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&snapshot.document).map_err(|error| error.to_string())?
    );
    Ok(0)
}

/// Writes `document` over the source's stored document when it differs, and
/// reports no change when it does not. `saved` is the one-word report of a
/// written change.
async fn write(
    client: &mut Client,
    listing: &SourceListing,
    snapshot: &SettingsDocument,
    document: Value,
    saved: &str,
) -> Result<i32> {
    if unchanged(&listing.schema, &document, &snapshot.document) {
        println!("No change.");
        return Ok(0);
    }
    client
        .typed::<SettingsDocument>(
            "settings.update",
            params(UpdateRequest {
                source: listing.source.clone(),
                scope: Scope::User,
                expected_revision: snapshot.revision.clone(),
                document,
            }),
        )
        .await?;
    println!("{}: {saved}", listing.source);
    Ok(0)
}

/// The user's text from `path` or stdin, parsed as one JSON document. Stdin
/// text is kept in a draft from the start: whatever the write then decides,
/// nothing the user piped is lost. Returns the document and the draft the
/// caller removes once the write is done.
fn input(options: &Options, source: &str, path: &str) -> Result<(Value, Option<editor::Draft>)> {
    let mut text = String::new();
    let (draft, kept) = if path == "-" {
        std::io::stdin().read_to_string(&mut text)?;
        let draft = editor::Draft::open_text(&options.home, source, "json", &text)
            .map_err(|error| error.to_string())?;
        let kept = draft.path().display().to_string();
        (Some(draft), Some(kept))
    } else {
        text = std::fs::read_to_string(path).map_err(|error| format!("{path}: {error}"))?;
        (None, None)
    };
    let document: Value = match serde_json::from_str(&text) {
        Ok(document) => document,
        Err(error) => match kept {
            Some(kept) => {
                return Err(format!("{error} Your text is kept in {kept}.").into());
            }
            None => return Err(error.to_string().into()),
        },
    };
    Ok((document, draft))
}

async fn set(client: &mut Client, options: &Options, source: &str, path: &str) -> Result<i32> {
    let (document, draft) = input(options, source, path)?;
    let listing = declaration(client, source).await?;
    let snapshot = read(client, options, source).await?;
    let outcome = write(client, &listing, &snapshot, document, "saved").await;
    match (outcome, draft) {
        (Err(error), Some(draft)) => {
            Err(format!("{error} Your text is kept in {}.", draft.path().display()).into())
        }
        (outcome, draft) => {
            if let Some(draft) = draft {
                draft.remove();
            }
            outcome
        }
    }
}

async fn edit(client: &mut Client, options: &Options, source: &str) -> Result<i32> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err(format!(
            "settings edit needs a terminal; settings set {source} PATH writes a file, or - its input"
        )
        .into());
    }
    let listing = declaration(client, source).await?;
    let snapshot = read(client, options, source).await?;
    let text = serde_json::to_string_pretty(&snapshot.document)
        .map(|text| format!("{text}\n"))
        .map_err(|error| error.to_string())?;
    let draft = editor::Draft::open_text(&options.home, source, "json", &text)
        .map_err(|error| error.to_string())?;
    let kept = draft.path().display().to_string();
    let mut command = editor::command(draft.path());
    let program = command.get_program().to_string_lossy().into_owned();
    let status = match command.status() {
        Ok(status) => status,
        Err(error) => {
            draft.remove();
            return Err(format!("{program}: {error}").into());
        }
    };
    if !status.success() {
        return Err(format!(
            "{} Nothing was written. Your text is kept in {kept}.",
            editor::exited(status)
        )
        .into());
    }
    let text = draft
        .text()
        .map_err(|error| format!("{error} Your text is kept in {kept}."))?;
    let document: Value = serde_json::from_str(&text)
        .map_err(|error| format!("{error} Your text is kept in {kept}."))?;
    let outcome = write(client, &listing, &snapshot, document, "saved").await;
    if outcome.is_ok() {
        draft.remove();
    }
    outcome.map_err(|error| format!("{error} Your text is kept in {kept}.").into())
}

async fn reset(client: &mut Client, options: &Options, source: &str) -> Result<i32> {
    let listing = declaration(client, source).await?;
    let snapshot = read(client, options, source).await?;
    let document = default_document(&listing.schema);
    if snapshot.document == document {
        println!("{source}: already at defaults");
        return Ok(0);
    }
    client
        .typed::<SettingsDocument>(
            "settings.update",
            params(UpdateRequest {
                source: listing.source.clone(),
                scope: Scope::User,
                expected_revision: snapshot.revision.clone(),
                document,
            }),
        )
        .await?;
    println!("{source}: reset to defaults");
    Ok(0)
}
