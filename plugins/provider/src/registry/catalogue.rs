//! What the endpoints last said they serve, kept on disk so that neither a
//! picker nor startup needs the network.

use super::*;

/// What the endpoints said they serve the last time each answered, and the
/// context window of every model that stated one. One file, because it is one
/// answer: a picker opens on its names and compaction reads its numbers.
type Catalogue = BTreeMap<String, Option<usize>>;

fn catalogue_cache() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".elmee/model-catalogue.json"))
}

fn read_catalogue() -> Catalogue {
    catalogue_cache()
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|data| serde_json::from_slice(&data).ok())
        .unwrap_or_default()
}

/// What endpoints have said about their own models' windows, kept live in
/// memory as this process discovers new catalogues.
static LEARNED: std::sync::Mutex<Option<BTreeMap<String, usize>>> = std::sync::Mutex::new(None);

pub(super) fn learned_window(spec: &str) -> Option<usize> {
    let mut table = LEARNED.lock().unwrap();
    table
        .get_or_insert_with(|| {
            read_catalogue().into_iter().filter_map(|(spec, window)| Some((spec, window?))).collect()
        })
        .get(spec)
        .copied()
}

/// When the endpoints were last asked what they serve, in this process.
static ASKED: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

/// How long an answer about what the endpoints serve is taken as current.
const CATALOGUE_AGE: std::time::Duration = std::time::Duration::from_secs(300);

/// Whether the endpoints were asked recently enough not to be asked again.
pub fn catalogue_is_fresh() -> bool {
    ASKED.lock().unwrap().is_some_and(|asked| asked.elapsed() < CATALOGUE_AGE)
}

/// Every model this machine can name without asking anyone: the ones its
/// files declare, then what each endpoint said the last time it answered.
///
/// A picker opens on this at once. Asking the endpoints is a network round
/// trip each, and one that is switched off takes its whole timeout to say
/// nothing — which is not something to sit through every time a list is
/// opened to look at.
pub fn known_models(cwd: &Path) -> Result<Vec<String>> {
    let registry = load(cwd)?;
    Ok(known_specs(&registry))
}

/// The window of every model this machine knows one for: what it declared,
/// else what the endpoint said when last asked. Read afresh, because a list
/// that was just asked for has just written what it heard.
pub fn known_windows(cwd: &Path) -> Result<BTreeMap<String, usize>> {
    let registry = load(cwd)?;
    let mut windows: BTreeMap<String, usize> =
        read_catalogue().into_iter().filter_map(|(spec, window)| Some((spec, window?))).collect();
    windows.extend(registry.windows);
    Ok(windows)
}

pub(super) fn known_specs(registry: &Registry) -> Vec<String> {
    let mut known: Vec<String> = registry
        .entries
        .iter()
        .flat_map(|entry| entry.declared.iter().map(move |model| crate::spec(&entry.name, model)))
        .collect();
    let served = |spec: &str| {
        spec.split_once('/').is_some_and(|(provider, id)| {
            registry.entries.iter().any(|entry| {
                entry.name == provider && entry.discover != Some(false) && entry.matches_discovery(id)
            })
        })
    };
    for spec in read_catalogue().into_keys() {
        if served(&spec) && !known.contains(&spec) {
            known.push(spec);
        }
    }
    known
}

/// Keep what the endpoints just said, so the next start knows it without
/// asking. An endpoint that did not answer keeps what it said last: being
/// unreachable today is not having stopped serving anything.
pub(crate) fn remember_models(answered: &[crate::Model], silent: &[&str]) {
    *ASKED.lock().unwrap() = Some(std::time::Instant::now());
    update_catalogue(answered, |spec| {
        silent.iter().any(|provider| spec.starts_with(&format!("{provider}/")))
    });
}

pub(super) fn remember_provider_models(provider: &str, answered: &[crate::Model]) {
    let prefix = format!("{provider}/");
    update_catalogue(answered, |spec| !spec.starts_with(&prefix));
}

fn update_catalogue(answered: &[crate::Model], keep: impl Fn(&str) -> bool) {
    let Some(path) = catalogue_cache() else { return };
    let before = read_catalogue();
    let mut seen: Catalogue =
        before.iter().filter(|(spec, _)| keep(spec)).map(|(spec, window)| (spec.clone(), *window)).collect();
    // A model that states no window this time — one LM Studio has not loaded
    // yet — keeps the one it stated before, which is what it will most likely
    // be loaded with again.
    seen.extend(answered.iter().map(|model| {
        let before = before.get(&model.id).copied().flatten();
        (model.id.clone(), model.context_window.or(before))
    }));
    if seen != before {
        *LEARNED.lock().unwrap() =
            Some(seen.iter().filter_map(|(spec, window)| Some((spec.clone(), (*window)?))).collect());
        // A cache: losing it costs one slower list, so it is not synced.
        let _ = elmee_plugin_atomic::write(
            &path,
            &serde_json::to_vec(&seen).unwrap_or_default(),
            elmee_plugin_atomic::Options { durable: false, ..Default::default() },
        );
    }
}
