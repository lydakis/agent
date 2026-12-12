//! `/model`: the lead's model, effort and speed, picked from what every
//! provider lists. A model of the other family takes the lead's history
//! with it, written again in that family's shape.
use serde_json::Value;

pub struct Picker {
    /// `provider/id`, as the daemon names a bot's model.
    models: Vec<String>,
    /// Typed to narrow the list.
    pub filter: String,
    pick: usize,
    /// Each provider's effort levels, no effort first: its default; and
    /// by `provider/id`, those of a model that also runs in persistent
    /// mode.
    efforts: std::collections::HashMap<String, Vec<Option<String>>>,
    /// The effort picked; the picked model's provider default when that
    /// provider has no such level.
    effort: Option<String>,
    /// The speed picked: `standard`, or a faster tier where the picked
    /// model serves it.
    pub speed: &'static str,
    /// Tab moved ← and → from effort to speed.
    pub on_speed: bool,
    /// Why a provider listed nothing.
    pub refused: Vec<String>,
    /// Opened before the listing came, asked at that instant: the model
    /// in use alone, and `reading…` under it until the rest land.
    pub reading: Option<std::time::Instant>,
    /// Why the listing could not be read.
    pub failed: Option<String>,
}

/// A spot on `/model`'s footer a click acts on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Click {
    /// Effort's name or value: ← and → move to it.
    Effort,
    /// Speed's name or value: ← and → move to it.
    Speed,
    /// The `‹` on the value ← and → are on.
    Less,
    /// The `›` on the value ← and → are on.
    More,
}

impl Picker {
    /// The models of every binding, from a `provider_models` answer and
    /// `ready.providers`, less the ones the person hides, the current one
    /// picked. A provider that would not list still offers the current
    /// model.
    pub fn new(
        listing: &Value,
        providers: &Value,
        hidden: &std::collections::HashSet<String>,
        current: &str,
        effort: Option<&str>,
    ) -> Self {
        let provider = current.split_once('/').map_or(current, |(p, _)| p);
        // The listing says each provider's effort levels as the daemon
        // binds it now, a provider added since this client connected
        // included; `ready.providers` answers for a listing that does not.
        let listed = &listing["providers"];
        let mut names: Vec<&String> = listed
            .as_object()
            .filter(|all| all.values().any(|entry| !entry["family"].is_null()))
            .or(providers.as_object())
            .map(|all| all.keys().collect())
            .unwrap_or_default();
        // The lead's own provider first.
        names.sort_by_key(|name| (name.as_str() != provider, name.as_str()));
        let mut models: Vec<String> = Vec::new();
        let mut refused = Vec::new();
        let mut efforts = std::collections::HashMap::new();
        for name in names {
            let answer = &listing["providers"][name];
            if let Some(error) = answer["error"].as_str() {
                refused.push(format!("{name}: {}", crate::status::cause(error)));
            }
            for model in answer["models"].as_array().into_iter().flatten() {
                if let Some(id) = model["id"].as_str() {
                    models.push(format!("{name}/{id}"));
                }
            }
            let levels = match &answer["efforts"] {
                Value::Null => &providers[name.as_str()]["efforts"],
                levels => levels,
            };
            let levels = std::iter::once(None)
                .chain(
                    (levels.as_array().into_iter().flatten())
                        .filter_map(Value::as_str)
                        .map(|e| Some(e.to_owned())),
                )
                .collect::<Vec<_>>();
            let persistent = match &answer["persistent"] {
                Value::Null => &providers[name.as_str()]["persistent"],
                models => models,
            };
            for model in (persistent.as_array().into_iter().flatten()).filter_map(Value::as_str) {
                let mut levels = levels.clone();
                levels.push(Some("persistent".to_owned()));
                efforts.insert(format!("{name}/{model}"), levels);
            }
            efforts.insert(name.clone(), levels);
        }
        models.retain(|m| m == current || !hidden.contains(m));
        if !models.iter().any(|m| m == current) {
            models.insert(0, current.to_owned());
        }
        let pick = models.iter().position(|m| m == current).unwrap_or(0);
        // The lead's own effort, offered on its model even unlisted, and on
        // its provider's other models unless it is persistent, which only
        // the models listed for it take.
        let shared = efforts
            .entry(provider.to_owned())
            .or_insert_with(|| vec![None])
            .clone();
        let keys = match effort {
            Some("persistent") => vec![current],
            _ if efforts.contains_key(current) => vec![current, provider],
            _ => vec![provider],
        };
        for key in keys {
            let levels = efforts
                .entry(key.to_owned())
                .or_insert_with(|| shared.clone());
            if let Some(effort) = effort
                && !levels.iter().any(|e| e.as_deref() == Some(effort))
            {
                levels.push(Some(effort.to_owned()));
            }
        }
        Picker {
            models,
            filter: String::new(),
            pick,
            efforts,
            effort: effort.map(str::to_owned),
            speed: "standard",
            on_speed: false,
            refused,
            reading: None,
            failed: None,
        }
    }

    /// The effort levels of the picked model, no effort first: its
    /// provider's, and persistent where it runs in that mode.
    fn levels(&self) -> &[Option<String>] {
        let shown = self.shown();
        let model = shown.get(self.at()).copied().unwrap_or_default();
        let provider = provider(model).unwrap_or_default();
        (self
            .efforts
            .get(model)
            .or_else(|| self.efforts.get(provider)))
        .map_or(&[None], Vec::as_slice)
    }

    /// Where the effort picked is among the picked model's levels.
    fn effort_at(&self) -> usize {
        let levels = self.levels();
        (levels.iter()).position(|e| *e == self.effort).unwrap_or(0)
    }

    /// The models the filter leaves, best first.
    pub fn shown(&self) -> Vec<&str> {
        self.found().into_iter().map(|(model, _)| model).collect()
    }

    /// The models the filter leaves, best first, each with where the
    /// letters typed are in its name as `named` gives it. A model is found
    /// by that name or by its id, as `us.anthropic` finds one Bedrock
    /// region's; found by its id, no letters of the name are marked.
    pub fn found(&self) -> Vec<(&str, Vec<usize>)> {
        use crate::fuzzy::{better, find, order};
        let found = self.models.iter().map(|id| {
            let name = find(&named(id), &self.filter);
            let best = better(name.clone(), find(id, &self.filter));
            best.map(|mut best| {
                if name.as_ref() != Some(&best) {
                    best.at.clear();
                }
                best
            })
        });
        (order(found, |_| 0.0).into_iter())
            .map(|(at, found)| (self.models[at].as_str(), found.at))
            .collect()
    }

    /// Where the pick is among `shown()`.
    pub fn at(&self) -> usize {
        self.pick.min(self.shown().len().saturating_sub(1))
    }

    pub fn up(&mut self) {
        let len = self.shown().len().max(1);
        self.pick = (self.at() + len - 1) % len;
    }

    pub fn down(&mut self) {
        let len = self.shown().len().max(1);
        self.pick = (self.at() + 1) % len;
    }

    pub fn narrow(&mut self, filter: String) {
        self.filter = filter;
        self.pick = 0;
    }

    /// What the person did on the picker opened before the listing came:
    /// what they typed still narrows it, and the effort and speed they
    /// set stand while the pick is on the same model.
    pub fn keep(&mut self, open: &Picker) {
        self.on_speed = open.on_speed;
        // Nothing typed: it stays on the model in use.
        if !open.filter.is_empty() {
            self.narrow(open.filter.clone());
        }
        let model = |picker: &Picker| picker.chosen().map(|(model, _)| model);
        if model(self).is_some() && model(self) == model(open) {
            self.effort = open.effort.clone();
            self.speed = open.speed;
        }
    }

    pub fn less(&mut self) {
        let at = self.effort_at().saturating_sub(1);
        self.effort = self.levels()[at].clone();
    }

    pub fn more(&mut self) {
        let levels = self.levels();
        let at = (self.effort_at() + 1).min(levels.len() - 1);
        self.effort = levels[at].clone();
    }

    /// Steps the speed by `by` among `speeds`, those the picked model
    /// serves.
    pub fn step_speed(&mut self, speeds: &[&'static str], by: isize) {
        let at = speeds.iter().position(|s| *s == self.speed).unwrap_or(0);
        let at = (at as isize + by).clamp(0, speeds.len() as isize - 1);
        self.speed = speeds[at as usize];
    }

    /// Keeps the speed to `speeds`, those the picked model serves: a speed
    /// it lacks is standard, and with standard alone ← and → are effort's.
    pub fn fit(&mut self, speeds: &[&'static str]) {
        if !speeds.contains(&self.speed) {
            self.speed = "standard";
        }
        if speeds.len() < 2 {
            self.on_speed = false;
        }
    }

    /// What a click on the footer's `click` does: moves ← and → to the
    /// value, or steps the one they are on.
    pub fn click(&mut self, click: Click, speeds: &[&'static str]) {
        match click {
            Click::Effort => self.on_speed = false,
            Click::Speed => self.on_speed = speeds.len() > 1,
            Click::Less if self.on_speed => self.step_speed(speeds, -1),
            Click::More if self.on_speed => self.step_speed(speeds, 1),
            Click::Less => self.less(),
            Click::More => self.more(),
        }
    }

    pub fn effort(&self) -> Option<&str> {
        self.levels()[self.effort_at()].as_deref()
    }

    /// The model and effort picked, when the filter leaves any model.
    pub fn chosen(&self) -> Option<(String, Option<String>)> {
        let model = self.shown().get(self.at())?.to_string();
        Some((model, self.effort().map(str::to_owned)))
    }
}

/// The provider of a model as the daemon names it, `provider/id`: the
/// binding in `config.toml` that serves it, as `bedrock` for
/// `bedrock/us.anthropic.claude-opus-5-5-v1:0`. None for a bare id.
pub fn provider(model: &str) -> Option<&str> {
    let (provider, _) = model.split_once('/')?;
    Some(provider).filter(|p| !p.is_empty())
}

/// A model and the provider that serves it, `Opus 5.5 · bedrock`, where
/// a view lists or explains its agents' models: `/status`, `/model`, the
/// welcome. One Sonny shows models by: the name as people say it
/// (`label`), the provider after it in lower case as `config.toml` names
/// it, and the raw id only where it is picked or typed. Where room is
/// tight (the footer, a commons post, the sky's key) the name stands
/// alone; a table gives the provider a column of its own, as `/usage`.
pub fn named(model: &str) -> String {
    match provider(model) {
        Some(provider) => format!("{} · {provider}", label(model)),
        None => label(model),
    }
}

/// A model as people say it, from the id a daemon or provider gives:
/// `bedrock/us.anthropic.claude-opus-5-5-v1:0` is `Opus 5.5` and
/// `openai/gpt-6.1-sol` is `GPT 6.1 Sol`, as Claude Code's and Codex's
/// pickers show names, not ids. The provider, a region and the vendor go,
/// with `claude-`, a date, a version suffix (`-v1:0`) and a window
/// (`[1m]`); version numbers join with dots and words take capitals.
pub fn label(model: &str) -> String {
    const PREFIXES: [&str; 17] = [
        "us",
        "eu",
        "apac",
        "global",
        "jp",
        "au",
        "ca",
        "anthropic",
        "openai",
        "meta",
        "amazon",
        "mistral",
        "cohere",
        "ai21",
        "deepseek",
        "qwen",
        "google",
    ];
    let mut id = model.rsplit_once('/').map_or(model, |(_, id)| id);
    id = id.split('[').next().unwrap_or(id);
    while let Some((first, rest)) = id.split_once('.')
        && PREFIXES.contains(&first)
    {
        id = rest;
    }
    // A Bedrock version, `-v1:0` or `-1:0`.
    if let Some((rest, version)) = id.rsplit_once('-')
        && version.contains(':')
    {
        id = rest;
    }
    let claude = id.strip_prefix("claude-");
    let mut words: Vec<&str> = claude
        .unwrap_or(id)
        .split('-')
        .filter(|w| !w.is_empty())
        .collect();
    // A date: `20250929`, or `2025-09-29`; or `latest`.
    let digits = |w: &str, n: usize| w.len() == n && w.bytes().all(|b| b.is_ascii_digit());
    if words.last().is_some_and(|w| digits(w, 8) || *w == "latest") {
        words.pop();
    }
    if let [.., y, m, d] = words[..]
        && digits(y, 4)
        && digits(m, 2)
        && digits(d, 2)
    {
        words.truncate(words.len() - 3);
    }
    let mut out: Vec<String> = Vec::new();
    let mut joining = false;
    for word in words {
        let number = (1..=2).contains(&word.len()) && word.bytes().all(|b| b.is_ascii_digit());
        if number
            && joining
            && let Some(last) = out.last_mut()
        {
            last.push('.');
            last.push_str(word);
            continue;
        }
        joining = number;
        out.push(match word {
            "gpt" | "oss" => word.to_uppercase(),
            // `o3`, `4o`, `120b` stay as they are written.
            _ if word.bytes().any(|b| b.is_ascii_digit()) => word.to_owned(),
            _ => {
                let mut chars = word.chars();
                chars.next().map_or_else(String::new, |first| {
                    first.to_uppercase().chain(chars).collect()
                })
            }
        });
    }
    // An old Claude id names its version before its kind.
    if claude.is_some()
        && out
            .first()
            .is_some_and(|w| w.starts_with(|c: char| c.is_ascii_digit()))
    {
        out.insert(0, "Claude".into());
    }
    match out.is_empty() {
        true => model.to_owned(),
        false => out.join(" "),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_model_is_named_as_people_say_it() {
        for (id, said) in [
            ("bedrock/us.anthropic.claude-opus-5-5-v1:0", "Opus 5.5"),
            ("anthropic/claude-opus-5-5", "Opus 5.5"),
            ("claude-opus-4-8[1m]", "Opus 4.8"),
            (
                "bedrock/global.anthropic.claude-sonnet-4-5-20250929-v1:0",
                "Sonnet 4.5",
            ),
            ("anthropic/claude-3-5-sonnet-20241022", "Claude 3.5 Sonnet"),
            ("openai/gpt-6.1-sol", "GPT 6.1 Sol"),
            ("chatgpt/gpt-5.1-codex-max", "GPT 5.1 Codex Max"),
            ("bedrock/openai.gpt-oss-120b-1:0", "GPT OSS 120b"),
            ("openai/o3", "o3"),
            ("gemini-2.5-pro", "Gemini 2.5 Pro"),
            ("demo/scripted", "Scripted"),
            ("gpt-4o-2024-08-06", "GPT 4o"),
        ] {
            assert_eq!(label(id), said, "{id}");
        }
    }

    #[test]
    fn a_model_is_named_with_the_provider_that_serves_it() {
        let id = "bedrock/us.anthropic.claude-opus-5-5-v1:0";
        assert_eq!(provider(id), Some("bedrock"));
        assert_eq!(named(id), "Opus 5.5 · bedrock");
        assert_eq!(named("chatgpt/gpt-6.1-sol"), "GPT 6.1 Sol · chatgpt");
        // A bare id has no provider to name.
        assert_eq!(provider("claude-opus-4-8[1m]"), None);
        assert_eq!(named("claude-opus-4-8[1m]"), "Opus 4.8");
        assert_eq!(provider("/gpt-6"), None);
    }
    use serde_json::json;

    #[test]
    fn what_was_set_before_the_listing_came_stands_on_the_same_model() {
        let providers = json!({
            "openai": {"family": "responses", "efforts": ["low", "medium", "high", "xhigh"]},
            "anthropic": {"family": "anthropic", "efforts": ["low", "max"]},
        });
        let listing = json!({"providers": {
            "anthropic": {"models": [{"id": "claude-opus-5-5"}]},
            "openai": {"models": [{"id": "gpt-6"}, {"id": "gpt-6-luna"}]},
        }});
        let picker = |listing: &Value| {
            Picker::new(
                listing,
                &providers,
                &Default::default(),
                "openai/gpt-6-luna",
                Some("high"),
            )
        };
        // Opened on the model in use alone; effort and speed set meanwhile.
        let mut open = picker(&json!({}));
        open.more();
        open.speed = "fast";
        let mut listed = picker(&listing);
        listed.keep(&open);
        assert_eq!(
            listed.chosen(),
            Some(("openai/gpt-6-luna".into(), Some("xhigh".into())))
        );
        assert_eq!(listed.speed, "fast");
        // Typed meanwhile: the pick moves, and nothing set for the model
        // in use goes with it.
        open.narrow("opus".into());
        let mut listed = picker(&listing);
        listed.keep(&open);
        assert_eq!(
            listed.chosen(),
            Some(("anthropic/claude-opus-5-5".into(), None))
        );
        assert_eq!(listed.speed, "standard");
    }

    #[test]
    fn persistent_is_offered_on_the_models_its_provider_lists_alone() {
        let providers = json!({
            "openai": {"family": "responses", "efforts": ["low", "max"], "persistent": ["gpt-6.3-astra"]},
            "bedrock-openai": {"family": "responses", "efforts": ["low", "max"], "persistent": []},
        });
        let listing = json!({"providers": {
            "openai": {"models": [{"id": "gpt-6.3-astra"}, {"id": "gpt-6.2-astra"}]},
            "bedrock-openai": {"models": [{"id": "openai.gpt-6.3-astra"}]},
        }});
        let levels = |model: &str| {
            let picker = Picker::new(&listing, &providers, &Default::default(), model, None);
            picker.levels().to_vec()
        };
        let named = |levels: &[&str]| {
            std::iter::once(None)
                .chain(levels.iter().map(|l| Some((*l).to_owned())))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            levels("openai/gpt-6.3-astra"),
            named(&["low", "max", "persistent"])
        );
        assert_eq!(levels("openai/gpt-6.2-astra"), named(&["low", "max"]));
        assert_eq!(
            levels("bedrock-openai/openai.gpt-6.3-astra"),
            named(&["low", "max"])
        );
        // Opened on a lead already in persistent mode, its other models
        // still stop at max, so moving to one picks no persistent.
        let mut open = Picker::new(
            &listing,
            &providers,
            &Default::default(),
            "openai/gpt-6.3-astra",
            Some("persistent"),
        );
        assert_eq!(open.effort(), Some("persistent"));
        open.down();
        assert_eq!(open.levels(), named(&["low", "max"]));
        assert_eq!(open.chosen(), Some(("openai/gpt-6.2-astra".into(), None)));
    }

    #[test]
    fn every_family_is_offered_and_the_current_choice_picked() {
        let providers = json!({
            "openai": {"family": "responses", "efforts": ["low", "medium", "high", "xhigh"]},
            "chatgpt": {"family": "responses", "efforts": ["low", "medium", "high", "xhigh"]},
            "anthropic": {"family": "anthropic", "efforts": ["low", "max"]},
        });
        let listing = json!({"providers": {
            "openai": {"models": [{"id": "gpt-6"}, {"id": "gpt-6-luna"}]},
            "chatgpt": {"models": [{"id": "gpt-6-luna"}]},
            "anthropic": {"models": [{"id": "claude-opus-5-5"}]},
        }});
        let mut picker = Picker::new(
            &listing,
            &providers,
            &Default::default(),
            "chatgpt/gpt-6-luna",
            Some("high"),
        );
        assert_eq!(
            picker.shown(),
            [
                "chatgpt/gpt-6-luna",
                "anthropic/claude-opus-5-5",
                "openai/gpt-6",
                "openai/gpt-6-luna"
            ]
        );
        assert_eq!(
            picker.chosen(),
            Some(("chatgpt/gpt-6-luna".into(), Some("high".into())))
        );
        // A model of the other family offers its own provider's levels: one
        // it lacks goes as its default.
        picker.down();
        assert_eq!(
            picker.chosen(),
            Some(("anthropic/claude-opus-5-5".into(), None))
        );
        picker.more();
        picker.more();
        assert_eq!(picker.effort(), Some("max"));
        picker.less();
        assert_eq!(picker.effort(), Some("low"));
        // The level picked holds where the next model has it.
        picker.down();
        assert_eq!(
            picker.chosen(),
            Some(("openai/gpt-6".into(), Some("low".into())))
        );
        picker.more();
        picker.more();
        picker.more();
        assert_eq!(
            picker.chosen(),
            Some(("openai/gpt-6".into(), Some("xhigh".into())))
        );
        picker.more();
        assert_eq!(picker.effort(), Some("xhigh"));
        picker.narrow("LUNA".into());
        assert_eq!(picker.shown().len(), 2);
        assert_eq!(picker.at(), 0);
        // The letters in order find a model, as fzf's do.
        // The letters are marked in the name the row shows,
        // `GPT 6 Luna · chatgpt`.
        picker.narrow("g6l".into());
        assert_eq!(picker.shown(), ["chatgpt/gpt-6-luna", "openai/gpt-6-luna"]);
        assert_eq!(picker.found()[0].1, [0, 4, 6]);
        // The provider finds its models.
        picker.narrow("open".into());
        assert_eq!(picker.shown(), ["openai/gpt-6", "openai/gpt-6-luna"]);
        // So does an id, though none of the name is marked.
        picker.narrow("gpt-6-l".into());
        assert_eq!(picker.shown(), ["chatgpt/gpt-6-luna", "openai/gpt-6-luna"]);
        assert!(picker.found()[0].1.is_empty());
        picker.narrow("nothing".into());
        assert_eq!(picker.chosen(), None);
    }

    #[test]
    fn a_provider_that_would_not_list_still_offers_the_current_model() {
        let providers = json!({"anthropic": {"family": "anthropic", "efforts": ["low"]}});
        let listing = json!({"providers": {"anthropic": {"error": "unauthorized"}}});
        let mut picker = Picker::new(
            &listing,
            &providers,
            &Default::default(),
            "anthropic/claude-opus-5-5",
            None,
        );
        assert_eq!(picker.shown(), ["anthropic/claude-opus-5-5"]);
        // A code the table does not know is said as it is, never guessed.
        assert_eq!(picker.refused, ["anthropic: unauthorized"]);
        assert_eq!(picker.effort(), None);
        picker.less();
        assert_eq!(picker.effort(), None);
    }

    #[test]
    fn a_provider_added_after_connecting_is_offered_from_the_listing() {
        // `ready.providers` as it was when this client connected.
        let providers = json!({"openai": {"family": "responses"}});
        let listing = json!({"providers": {
            "openai": {"family": "responses", "models": [{"id": "gpt-6"}]},
            "second": {"family": "responses", "models": [{"id": "gpt-6"}]},
            "anthropic": {"family": "anthropic", "models": [{"id": "claude-opus-5-5"}]},
        }});
        let picker = Picker::new(
            &listing,
            &providers,
            &Default::default(),
            "openai/gpt-6",
            None,
        );
        assert_eq!(
            picker.shown(),
            ["openai/gpt-6", "anthropic/claude-opus-5-5", "second/gpt-6"]
        );
        // Its efforts come from the listing too.
        let listing = json!({"providers": {
            "second": {"family": "responses", "efforts": ["low", "high"],
                       "models": [{"id": "gpt-6"}]},
        }});
        let mut picker = Picker::new(
            &listing,
            &providers,
            &Default::default(),
            "second/gpt-6",
            None,
        );
        picker.more();
        assert_eq!(picker.effort(), Some("low"));
    }

    #[test]
    fn a_model_the_person_hides_is_not_offered_unless_it_runs_now() {
        let providers = json!({"openai": {"family": "responses"}});
        let listing = json!({"providers": {
            "openai": {"models": [{"id": "gpt-6"}, {"id": "old"}, {"id": "gpt-6-luna"}]},
        }});
        let hidden = ["openai/old".to_owned(), "openai/gpt-6-luna".to_owned()].into();
        let picker = Picker::new(&listing, &providers, &hidden, "openai/gpt-6", None);
        assert_eq!(picker.shown(), ["openai/gpt-6"]);
        let picker = Picker::new(&listing, &providers, &hidden, "openai/old", None);
        assert_eq!(picker.shown(), ["openai/gpt-6", "openai/old"]);
    }
}
