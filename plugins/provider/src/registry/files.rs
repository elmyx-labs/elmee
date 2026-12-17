//! models.json as it is written: the machine file, the smaller project file,
//! the built-in providers, and how they become a `Registry`.

use super::*;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ModelsFile {
    #[serde(default)]
    providers: BTreeMap<String, Option<ProviderConfig>>,
    default_model: Option<String>,
    /// Names for models, so a delegated agent can be pointed at "cheap" or
    /// "review" without a spec being written into a prompt. Machine-side only,
    /// and deliberately not mirrored on the project side even though
    /// `defaultModel` is: the model a session runs on is chosen by a person at
    /// startup and stands in the status line the whole time, while a child's
    /// is chosen by the model mid-turn. A checked-in file that quietly
    /// re-points the second is a different kind of surprise from one that
    /// suggests the first. Not roles — a role is what an agent is, lives in
    /// the project, and names no model at all.
    #[serde(default, rename = "modelAliases")]
    pub(super) aliases: BTreeMap<String, Roster>,
    /// Ordered fallback `provider/model` specs tried automatically with a
    /// process-local cooldown when the active model hits quota or 5xx errors.
    #[serde(default)]
    pub(super) fallbacks: Vec<String>,
}

/// One model, several models, or a named profile with notes on when to pick it.
#[derive(Deserialize, Clone)]
#[serde(untagged)]
pub(super) enum Roster {
    One(String),
    Many(Vec<String>),
    Profile {
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        models: Vec<String>,
        #[serde(default)]
        notes: Option<String>,
    },
}

impl Roster {
    pub(super) fn into_parts(self) -> (Vec<String>, Option<String>) {
        match self {
            Self::One(model) => (vec![model], None),
            Self::Many(models) => (models, None),
            Self::Profile { model, mut models, notes } => {
                if let Some(one) = model {
                    models.insert(0, one);
                }
                (models, notes.filter(|text| !text.trim().is_empty()))
            }
        }
    }
}

/// The deliberately smaller project-side schema. Unknown fields are rejected
/// rather than ignored so a checked-in `baseUrl` or `apiKeyEnv` never looks as
/// though it took effect. Provider transports belong in ~/.elmee/models.json.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectModelsFile {
    #[serde(default)]
    providers: BTreeMap<String, ProjectProviderConfig>,
    default_model: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProjectProviderConfig {
    #[serde(default)]
    models: Vec<ModelEntry>,
}

/// One provider as the machine file writes it. For a provider elmee already
/// knows, every field is optional: what is written replaces the built-in's
/// value and what is left out keeps it, so pointing LM Studio at another port
/// is one field rather than a whole entry restated.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProviderConfig {
    base_url: Option<String>,
    api: Option<String>,
    api_key: Option<String>,
    api_key_env: Option<String>,
    /// Take OAuth credentials from an `elmee login` account instead of a key:
    /// the name of the account kind, `"codex"`.
    subscription: Option<String>,
    /// What this client claims to implement, for an endpoint that serves its
    /// catalogue by version. Each model there declares a
    /// `minimal_client_version`, so this decides how much of the catalogue is
    /// offered. Machine-side only, like every other transport detail.
    client_version: Option<String>,
    /// Whether to ask the endpoint what else it serves.
    ///
    /// Absent means: ask when nothing is declared, and do not when something
    /// is. Listing models is how a person says which ones they want, and a
    /// gateway that serves four hundred would otherwise bury them; declaring
    /// none is how they say "show me what is there", which is the only way a
    /// local runtime whose models change weekly can be usable at all.
    discover: Option<bool>,
    /// Ask the endpoint when a terminal starts, so a model loaded since last
    /// time can be picked before the agent is built around another.
    discover_on_start: Option<bool>,
    /// Keep only discovered IDs starting with one of these.
    discover_prefixes: Option<Vec<String>>,
    /// Hide these discovered IDs, exactly as the endpoint names them.
    discover_exclude: Option<Vec<String>>,
    /// Where the endpoint lists its models: `"models"` (`{baseUrl}/models`)
    /// or `"lmstudio"`, LM Studio's own listing, which says the context each
    /// loaded model was given.
    listing: Option<String>,
    models: Option<Vec<ModelEntry>>,
}

fn subscription(name: Option<String>, api: Api, provider: &str) -> Result<Option<Subscription>> {
    match name.as_deref() {
        None => Ok(None),
        Some("codex") if api == Api::OpenAiResponses => Ok(Some(Subscription::Codex)),
        Some("codex") => Err(Error::Config(format!(
            "provider {provider}: subscription \"codex\" is incompatible with its API"
        ))),
        Some(name) => {
            Err(Error::Config(format!("provider {provider}: unknown subscription {name:?} (expected codex)")))
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelEntry {
    id: String,
    /// Tokens the model accepts. Endpoint catalogues do not report this
    /// consistently, so it is declared here or not known — and without it the
    /// compaction threshold is guesswork.
    context_window: Option<usize>,
}

/// The key a provider that names none takes from the environment.
///
/// `OPENAI_API_KEY` is a cloud credential, so it never goes to this machine's
/// own address: whatever listens on a local port — LM Studio, Ollama, a
/// stranger's process — would be handed it. `ELMEE_API_KEY` is elmee's own and
/// goes where it is pointed.
fn ambient_key(api: Api, base_url: &str) -> Option<String> {
    let cloud = || std::env::var("OPENAI_API_KEY").ok().filter(|_| !on_this_machine(base_url));
    match api {
        Api::OpenAiCompletions => std::env::var("ELMEE_API_KEY").ok().or_else(cloud),
        Api::OpenAiResponses => cloud(),
    }
}

pub(super) fn on_this_machine(base_url: &str) -> bool {
    let Some(host) = reqwest::Url::parse(base_url).ok().and_then(|url| url.host_str().map(str::to_owned))
    else {
        return false;
    };
    host == "localhost"
        || host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

/// An address with no path means its `/v1`, where every OpenAI-compatible
/// server listens; one with a path is used as written.
pub(super) fn endpoint(base_url: &str) -> String {
    let base_url = base_url.trim_end_matches('/');
    match reqwest::Url::parse(base_url) {
        Ok(url) if url.path() == "/" && url.query().is_none() && url.fragment().is_none() => {
            format!("{base_url}/v1")
        }
        _ => base_url.to_owned(),
    }
}

/// What to claim when asking the subscription endpoint for its catalogue.
///
/// Every model there declares a `minimal_client_version`, and the endpoint
/// hands over only the models at or below what the caller claims. Elmee's own
/// version is `0.1.0`, which sits under every gate in the catalogue, so asking
/// honestly returned nothing at all and a list compiled into the binary was the
/// only answer there could be — which is how a model the account had been
/// served for months stayed invisible.
///
/// A number above every gate rather than some real Codex release: this says
/// "do not filter by version", which is true, instead of claiming to be a
/// particular build of another program, which would not be. Identity is not in
/// this field — it is the `originator: elmee` header, and that stays honest.
/// The parameter reaches only the catalogue request; generation never carries
/// it, so nothing about a turn depends on it. `clientVersion` in models.json
/// overrides it for anyone who wants the version-gated view back.
const UNGATED_CATALOGUE: &str = "999.0.0";

pub(super) fn default_entries() -> Vec<ProviderEntry> {
    let local = |name: &str, base_url: String, discover_on_start, listing| ProviderEntry {
        name: name.to_owned(),
        api: Api::OpenAiCompletions,
        api_key: ambient_key(Api::OpenAiCompletions, &base_url),
        base_url,
        subscription: None,
        declared: Vec::new(),
        client_version: None,
        discover: None,
        discover_on_start,
        discover_prefixes: Vec::new(),
        discover_exclude: Vec::new(),
        listing,
    };
    vec![
        // Named for what it is, not for the dialect it speaks. This entry was
        // called `openai` once, and the name did exactly what a lying name
        // does: an agent asked to pick a model read "openai" in an error,
        // chose `openai/gpt-4.1`, and the request went to a local Ollama that
        // serves no such thing. The dialect lives in `api`, where it belongs;
        // a real OpenAI endpoint is one models.json entry away.
        local(
            "ollama",
            std::env::var("ELMEE_BASE_URL").unwrap_or_else(|_| "http://127.0.0.1:11434/v1".to_owned()),
            false,
            Listing::Models,
        ),
        // LM Studio's models are the ones loaded in it today, so its catalogue
        // is asked when a terminal starts: what was loaded since last time can
        // be picked before an agent is built around something else; and its
        // own listing is the one place it says how much context it loaded a
        // model with.
        local("lmstudio", "http://127.0.0.1:1234/v1".to_owned(), true, Listing::LmStudio),
        // Codex, once `elmee login` has been run — signed in to with a ChatGPT
        // account, which is what pays for it, but Codex is what is asked and
        // what decides what is served. It keeps a real catalogue including each
        // model's own context window, so that catalogue *is* the list: nothing
        // is declared here, and a model that appears this week needs no release.
        // `discover` stays explicit rather than implied by the empty list — a
        // person pinning a favourite in models.json would otherwise switch
        // discovery off and silently shrink their own model list.
        ProviderEntry {
            name: "codex".to_owned(),
            api: Api::OpenAiResponses,
            base_url: "https://chatgpt.com/backend-api/codex".to_owned(),
            api_key: None,
            subscription: Some(Subscription::Codex),
            declared: Vec::new(),
            client_version: Some(UNGATED_CATALOGUE.to_owned()),
            discover: Some(true),
            discover_on_start: false,
            discover_prefixes: Vec::new(),
            discover_exclude: Vec::new(),
            listing: Listing::Models,
        },
    ]
}

fn validate_subscription_endpoint(
    subscription: Option<Subscription>,
    base_url: &str,
    provider: &str,
) -> Result<()> {
    let expected = match subscription {
        Some(Subscription::Codex) => "https://chatgpt.com/backend-api/codex",
        None => return Ok(()),
    };
    if base_url != expected {
        return Err(Error::Config(format!(
            "provider {provider}: subscription credentials may only be sent to {expected}, not {base_url}"
        )));
    }
    Ok(())
}

pub fn load(cwd: &Path) -> Result<Registry> {
    let mut entries = default_entries();
    let mut default_model = None;
    let mut windows: BTreeMap<String, usize> = BTreeMap::new();
    let mut aliases = BTreeMap::new();
    let mut alias_notes = BTreeMap::new();
    let mut fallbacks = Vec::new();
    let project_path = cwd.join(".elmee/models.json");
    if let Some(home) = std::env::var_os("HOME") {
        let path = PathBuf::from(home).join(".elmee/models.json");
        if let Ok(text) = std::fs::read_to_string(&path) {
            let mut file: ModelsFile = serde_json::from_str(&text)
                .map_err(|error| Error::Config(format!("{}: {error}", path.display())))?;
            // Taken out before the rest is applied, because it is the one thing
            // in the file no other stage has an opinion about.
            for (name, roster) in std::mem::take(&mut file.aliases) {
                let (models, notes) = roster.into_parts();
                aliases.insert(name.clone(), models);
                if let Some(notes) = notes {
                    alias_notes.insert(name, notes);
                }
            }
            fallbacks = std::mem::take(&mut file.fallbacks);
            apply_machine_file(file, &path, &mut entries, &mut default_model, &mut windows)?;
            // In HOME (or through a link) the machine file also occupies the project path.
            if path == project_path || same_file(&path, &project_path) {
                return Ok(Registry { entries, default_model, windows, aliases, alias_notes, fallbacks });
            }
        }
    }
    if let Ok(text) = std::fs::read_to_string(&project_path) {
        let file: ProjectModelsFile = serde_json::from_str(&text).map_err(|error| {
            Error::Config(format!(
                "{}: {error}; project models may contain only defaultModel and model metadata; configure provider endpoints and credentials in ~/.elmee/models.json",
                project_path.display()
            ))
        })?;
        if file.default_model.is_some() {
            default_model = file.default_model;
        }
        for (name, provider) in file.providers {
            let Some(entry) = entries.iter_mut().find(|entry| entry.name == name) else {
                return Err(Error::Config(format!(
                    "{}: project refers to unknown provider {name:?}; declare its transport in ~/.elmee/models.json",
                    project_path.display()
                )));
            };
            for model in provider.models {
                if let Some(window) = model.context_window {
                    windows.insert(format!("{name}/{}", model.id), window);
                }
                if !entry.declared.contains(&model.id) {
                    entry.declared.push(model.id);
                }
            }
        }
    }
    Ok(Registry { entries, default_model, windows, aliases, alias_notes, fallbacks })
}

fn same_file(left: &Path, right: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (left.metadata(), right.metadata()) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

pub(super) fn apply_machine_file(
    file: ModelsFile,
    path: &Path,
    entries: &mut Vec<ProviderEntry>,
    default_model: &mut Option<String>,
    windows: &mut BTreeMap<String, usize>,
) -> Result<()> {
    if file.default_model.is_some() {
        *default_model = file.default_model;
    }
    for (name, provider) in file.providers {
        // `null` is how a machine says it does not want a built-in at all.
        let Some(provider) = provider else {
            entries.retain(|entry| entry.name != name);
            continue;
        };
        let known = entries.iter().position(|entry| entry.name == name);
        let built_in = known.map(|index| entries[index].clone());
        let required = |field: &str| {
            Error::Config(format!(
                "{}: provider {name}: {field} is required for a provider elmee does not know",
                path.display()
            ))
        };
        let api = match provider.api.as_deref() {
            Some("openai-completions") => Api::OpenAiCompletions,
            Some("openai-responses") => Api::OpenAiResponses,
            Some(other) => {
                return Err(Error::Config(format!(
                    "{}: provider {name}: unsupported api {other:?} (expected \
                         openai-completions or openai-responses)",
                    path.display()
                )));
            }
            None => built_in.as_ref().map(|entry| entry.api).ok_or_else(|| required("api"))?,
        };
        let subscription = match provider.subscription {
            Some(kind) => subscription(Some(kind), api, &name)?,
            None => built_in.as_ref().and_then(|entry| entry.subscription),
        };
        let base_url = match provider.base_url {
            Some(base_url) if subscription.is_none() => endpoint(&base_url),
            Some(base_url) => base_url.trim_end_matches('/').to_owned(),
            None => {
                built_in.as_ref().map(|entry| entry.base_url.clone()).ok_or_else(|| required("baseUrl"))?
            }
        };
        validate_subscription_endpoint(subscription, &base_url, &name)?;
        // An explicit `apiKeyEnv` opts out of ambient fallback so an unset
        // custom variable never silently sends `OPENAI_API_KEY` to another host.
        let api_key = match (provider.api_key, provider.api_key_env) {
            (Some(key), _) => Some(key),
            (None, Some(variable)) => std::env::var(variable).ok(),
            (None, None) => ambient_key(api, &base_url),
        };
        let declared = match provider.models {
            Some(models) => models
                .into_iter()
                .map(|model| {
                    if let Some(window) = model.context_window {
                        windows.insert(format!("{name}/{}", model.id), window);
                    }
                    model.id
                })
                .collect(),
            None => built_in.as_ref().map(|entry| entry.declared.clone()).unwrap_or_default(),
        };
        let inherited = built_in.unwrap_or_else(|| ProviderEntry {
            name: name.clone(),
            api,
            base_url: base_url.clone(),
            api_key: None,
            subscription: None,
            declared: Vec::new(),
            client_version: None,
            discover: None,
            discover_on_start: false,
            discover_prefixes: Vec::new(),
            discover_exclude: Vec::new(),
            listing: Listing::Models,
        });
        let listing = match provider.listing.as_deref() {
            None => inherited.listing,
            Some("models") => Listing::Models,
            Some("lmstudio") => Listing::LmStudio,
            Some(other) => {
                return Err(Error::Config(format!(
                    "{}: provider {name}: unknown listing {other:?} (expected models or lmstudio)",
                    path.display()
                )));
            }
        };
        let entry = ProviderEntry {
            name: name.clone(),
            api,
            base_url,
            api_key,
            subscription,
            declared,
            client_version: provider.client_version.or(inherited.client_version),
            discover: provider.discover.or(inherited.discover),
            discover_on_start: provider.discover_on_start.unwrap_or(inherited.discover_on_start),
            discover_prefixes: provider.discover_prefixes.unwrap_or(inherited.discover_prefixes),
            discover_exclude: provider.discover_exclude.unwrap_or(inherited.discover_exclude),
            listing,
        };
        match known {
            Some(index) => entries[index] = entry,
            None => entries.push(entry),
        }
    }
    Ok(())
}
