//! The models a provider lists for the credentials the daemon holds. Asked
//! only when a client wants them, never on the turn path, and kept for five
//! minutes, as Codex and OpenCode keep their catalogs. The daemon consults
//! the list only for a model's context window: a turn runs whatever model
//! it names, and for the tiers a model serves faster than standard where the
//! listing says them, as Codex reads `service_tiers` from its catalog.
use super::{Provider, Speed, Tiers, aws, connection_error, error_body, sanitize_error};
use crate::{Error, Result, codec::Family, fail};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::sync::{Arc, atomic::Ordering};
use std::time::{Duration, Instant};

const KEEP: Duration = Duration::from_secs(300);
const DEADLINE: Duration = Duration::from_secs(10);
/// Anthropic's pages hold 1,000 models; nobody lists fifty thousand.
const PAGES: usize = 50;
/// OpenRouter's catalog is the largest known, a few hundred KiB.
const LIMIT: usize = 8 * 1024 * 1024;
/// SHA-256 of an empty body, for a signer that signs the payload.
const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// Listings and refusals kept across all providers, about two replies'
/// worth; past it an answer is given but not kept.
const KEPT: usize = 2 * crate::output::MAX_EVENT;

/// The last answer, a refusal included, so a client asking again within
/// `KEEP` waits on neither the network nor a provider that is down, with
/// the bytes it holds of the transport's shared `KEPT`. A listing is kept
/// as its JSON text, so what it holds is what it counts.
#[derive(Default)]
pub struct Listing(
    tokio::sync::Mutex<Option<(Instant, Listed, Held)>>,
    /// What the last listing that answered says of each model: read per
    /// turn, so it is parsed once, as it arrives.
    std::sync::RwLock<Said>,
    /// Whether that listing named any model's tiers, so a call asks for
    /// none it did not, as on a provider whose listing never does.
    std::sync::atomic::AtomicBool,
);

/// Each listed model's context window, and its faster tiers where its entry
/// names `service_tiers` (an empty list says standard only).
#[derive(Default)]
struct Said {
    windows: std::collections::HashMap<String, u64>,
    tiers: std::collections::BTreeMap<String, Tiers>,
}

/// The bytes a kept answer holds of its transport's `KEPT`, given back
/// when it is replaced or the last provider sharing it is dropped, as a
/// reload that rebinds a provider drops the old one.
struct Held(Arc<super::Transport>, usize);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.listed.fetch_sub(self.1, Ordering::Relaxed);
    }
}

/// A JSON array of `{id, name?, context_tokens?, output_tokens?}`.
pub type Listed = Result<Arc<str>>;

/// The faster tiers a listing names, by model id.
type Tiered = std::collections::BTreeMap<String, Tiers>;

impl Provider {
    /// `{id, name?, context_tokens?, output_tokens?}` per model, ids without
    /// the provider prefix. Cacheable answers within the shared budget
    /// let concurrent callers share one request.
    /// Refused credentials are not kept, the provider's own 401 or 403
    /// included: a login made meanwhile (`aws sso login`, `agent login chatgpt`)
    /// is used on the next ask.
    pub async fn models(&self) -> Listed {
        let mut kept = self.listing.0.lock().await;
        if let Some((at, listed, _)) = kept.as_ref()
            && at.elapsed() < KEEP
        {
            return listed.clone();
        }
        // An expired answer gives its bytes back as it goes.
        kept.take();
        let listed: Listed = tokio::time::timeout(DEADLINE, self.list_models())
            .await
            .unwrap_or_else(|_| fail("provider_connection_timeout"))
            .and_then(|(models, tiers)| {
                let windows = models
                    .iter()
                    .filter_map(|entry| {
                        Some((
                            entry["id"].as_str()?.to_owned(),
                            entry["context_tokens"].as_u64()?,
                        ))
                    })
                    .collect();
                // Answered only if one reply could carry it. Its tiers are
                // told beside it, as `speeds`, so they are taken only if one
                // reply carries both; else the last that did stand.
                let text = serde_json::to_string(&models)?;
                let fits = text.len() <= crate::output::MAX_EVENT;
                let told = self.speeds_over(tiers.iter().map(|(id, t)| (id.clone(), *t)));
                let told = fits
                    && text.len() + crate::output::encoded_len(&told)? + 32
                        <= crate::output::MAX_EVENT;
                let mut said = self.listing.1.write().unwrap_or_else(|e| e.into_inner());
                said.windows = windows;
                if told {
                    let tiered = !tiers.is_empty();
                    said.tiers = tiers;
                    self.listing.2.store(tiered, Ordering::Relaxed);
                }
                drop(said);
                match fits {
                    true => Ok(text.into()),
                    false => Err(Error::with(
                        "provider_models_limit",
                        format!("{} models, {} bytes listed", models.len(), text.len()),
                    )),
                }
            });
        if listed.as_ref().is_err_and(|error| {
            ["provider_aws_credentials_", "provider_login_"]
                .iter()
                .any(|refused| error.code.starts_with(refused))
                || ["provider_http_401", "provider_http_403"].contains(&error.code.as_str())
        }) {
            return listed;
        }
        // A refusal holds its code and detail; it counts like a listing.
        let held = match &listed {
            Ok(text) => text.len(),
            Err(error) => 64 + error.code.len() + error.detail.as_ref().map_or(0, String::len),
        };
        let room = self
            .transport
            .listed
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |kept| {
                (kept + held <= KEPT).then_some(kept + held)
            });
        if room.is_ok() {
            *kept = Some((
                Instant::now(),
                listed.clone(),
                Held(self.transport.clone(), held),
            ));
        }
        listed
    }

    /// The context window the provider's listing gives `model`, from a
    /// listing a client asked for and the provider kept, however old: a
    /// turn sends the provider nothing it did not ask for.
    pub fn listed_window(&self, model: &str) -> Option<u64> {
        let said = self.listing.1.read().unwrap_or_else(|e| e.into_inner());
        said.windows.get(model).copied()
    }

    /// The faster tiers the provider's listing says `model` serves, from a
    /// listing a client asked for, however old; `None` where no listing
    /// that answered said them.
    pub(super) fn listed_tiers(&self, model: &str) -> Option<Tiers> {
        if !self.listing.2.load(Ordering::Relaxed) {
            return None;
        }
        let said = self.listing.1.read().unwrap_or_else(|e| e.into_inner());
        said.tiers.get(model).copied()
    }

    /// Every model the last listing gave tiers for, as `speeds` announces.
    pub(super) fn listed_speeds(&self) -> Vec<(String, Tiers)> {
        let said = self.listing.1.read().unwrap_or_else(|e| e.into_inner());
        said.tiers
            .iter()
            .map(|(model, tiers)| (model.clone(), *tiers))
            .collect()
    }

    /// A ChatGPT login refused with 401 is refreshed and tried once more,
    /// as a completion is.
    async fn list_models(&self) -> Result<(Vec<Value>, Tiered)> {
        self.keyed()?;
        let Some(login) = &self.login else {
            return self
                .fetch_models(None)
                .await
                .map_err(|error| sanitize_error(error, self.key.as_deref()));
        };
        let client = self.transport.lease().0;
        let session = login.current(client).await?;
        match self.fetch_models(Some(&session)).await {
            Err(error)
                if error.code == "provider_http_401" && login.reload(client, &session).await? =>
            {
                let session = login.current(client).await?;
                self.fetch_models(Some(&session))
                    .await
                    .map_err(|error| sanitize_error(error, Some(&session.token)))
            }
            listed => listed.map_err(|error| sanitize_error(error, Some(&session.token))),
        }
    }

    fn models_url(&self) -> reqwest::Url {
        // The listing sits beside the completion route: `.../v1/models`,
        // except on Bedrock Mantle, which lists every family at the host's
        // `/v1/models`, and Bedrock runtime, whose models are the inference
        // profiles the control plane in its region lists, signed under the
        // same name (docs/BEDROCK.md).
        let mut url = self.url.clone();
        let base = match aws::endpoint(&url) {
            Some((_, "bedrock-mantle")) => "/v1".to_owned(),
            Some((region, "bedrock")) => {
                let _ = url.set_host(Some(&format!("bedrock.{region}.amazonaws.com")));
                url.set_path("/inference-profiles");
                url.set_query(Some("maxResults=1000&typeEquals=SYSTEM_DEFINED"));
                return url;
            }
            _ => url
                .path()
                .rsplit_once('/')
                .map_or("", |(base, _)| base)
                .to_owned(),
        };
        url.set_path(&format!("{base}/models"));
        if self.family == Family::Anthropic && self.aws.is_none() {
            url.set_query(Some("limit=1000"));
        }
        url
    }

    /// Every page: Anthropic's listing pages with `has_more` and `last_id`,
    /// followed until done under the one deadline and body limit.
    async fn fetch_models(
        &self,
        session: Option<&super::login::Session>,
    ) -> Result<(Vec<Value>, Tiered)> {
        let mut room = LIMIT;
        let mut entries = Vec::new();
        let mut after: Option<String> = None;
        let runtime = matches!(aws::endpoint(&self.url), Some((_, "bedrock")));
        for _ in 0..PAGES {
            let mut url = self.models_url();
            if let Some(after) = &after {
                let name = if runtime { "nextToken" } else { "after_id" };
                url.query_pairs_mut().append_pair(name, after);
            }
            let mut page = self.fetch_page(session, url, &mut room).await?;
            let listed = match (page["data"].is_array(), page["models"].is_array()) {
                (true, _) => page["data"].take(),
                (false, true) => page["models"].take(),
                _ if runtime && page["inferenceProfileSummaries"].is_array() => {
                    profiles(page["inferenceProfileSummaries"].take())
                }
                _ => return Err(Error::with("invalid_provider_response", "model listing")),
            };
            if let Value::Array(listed) = listed {
                entries.extend(listed);
            }
            // Anthropic pages with `has_more` and `last_id`, AWS with
            // `nextToken`.
            let next = match page["has_more"] == true {
                true => Some(page["last_id"].as_str()),
                false => page["nextToken"].as_str().map(Some),
            };
            if next.is_none() {
                let listed = json!({"data": entries});
                let mut tiers = tiers(&listed);
                let mut models = parse(&listed)?;
                if self.url.host_str() == Some("api.openai.com") {
                    models.retain(|model| model["id"].as_str().is_some_and(openai_text));
                }
                // Mantle lists every family at one address; offer only those
                // this binding's wire format runs.
                if aws::endpoint(&self.url).is_some() {
                    models.retain(|model| {
                        model["id"]
                            .as_str()
                            .is_some_and(|id| bedrock_runs(self.family, id))
                    });
                }
                // Only the models it offers: what it hides or leaves out
                // keeps the catalog's, and the tiers stay within a listing.
                let offered: std::collections::HashSet<&str> = models
                    .iter()
                    .filter_map(|model| model["id"].as_str())
                    .collect();
                tiers.retain(|id, _| offered.contains(id.as_str()));
                return Ok((models, tiers));
            }
            match next.flatten() {
                Some(last) if after.as_deref() != Some(last) => after = Some(last.to_owned()),
                _ => {
                    return Err(Error::with(
                        "invalid_provider_response",
                        "model listing has more pages but no new page token",
                    ));
                }
            }
        }
        Err(Error::with(
            "provider_response_limit",
            format!("model listing runs past {PAGES} pages"),
        ))
    }

    async fn fetch_page(
        &self,
        session: Option<&super::login::Session>,
        url: reqwest::Url,
        room: &mut usize,
    ) -> Result<Value> {
        let (client, _lease) = self.transport.lease();
        let key = session.map(|s| &s.token).or(self.key.as_ref());
        let mut http = client.get(url.clone()).header("accept", "application/json");
        // The Bedrock control plane takes a Bedrock API key as a bearer
        // token, whichever family the runtime binding speaks.
        let control = matches!(aws::endpoint(&self.url), Some((_, "bedrock")));
        http = match (self.family, key) {
            (_, Some(key)) if control => http.bearer_auth(key),
            (Family::Responses, Some(key)) => http.bearer_auth(key),
            (Family::Anthropic, key) => {
                let http = http.header("anthropic-version", "2023-06-01");
                match key {
                    Some(key) => http.header("x-api-key", key),
                    None => http,
                }
            }
            (Family::Responses, None) => http,
        };
        if let Some(aws) = &self.aws {
            let keys = aws.current().await?;
            let payload = if aws::signs_payload(aws) {
                EMPTY_SHA256
            } else {
                aws::UNSIGNED_PAYLOAD
            };
            for (name, value) in aws.sign(&keys, "GET", &url, std::time::SystemTime::now(), payload)
            {
                http = http.header(name, value);
            }
        }
        // Started under the same bound as a turn's request, released once
        // the headers arrive.
        let admission = self.admit().await?;
        let response = http.send().await.map_err(connection_error)?;
        drop(admission);
        let status = response.status().as_u16();
        if !response.status().is_success() {
            let detail = error_body(response).await.and_then(|body| body.detail);
            return Err(Error {
                code: format!("provider_http_{status}"),
                detail,
                facts: None,
            });
        }
        let mut stream = response.bytes_stream();
        let mut body = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(connection_error)?;
            *room = room
                .checked_sub(chunk.len())
                .ok_or(Error::new("provider_response_limit"))?;
            body.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&body)
            .map_err(|_| Error::with("invalid_provider_response", "model listing"))
    }
}

/// OpenAI's listing names every model on the account, speech, embedding,
/// image and moderation ones included, with nothing to tell them apart but
/// the name. Leave out those families, which a Responses turn cannot run.
/// The families are read from OpenAI's model names (inferred from the
/// listing seen 2026-09-27, not from a published capability field).
fn openai_text(id: &str) -> bool {
    const NOT_TEXT: [&str; 13] = [
        "embedding",
        "tts",
        "whisper",
        "transcribe",
        "realtime",
        "audio",
        "dall-e",
        "image",
        "moderation",
        "davinci",
        "babbage",
        "sora",
        "search",
    ];
    // A fine-tuned model is named `ft:BASE:org:suffix:id`; only BASE says
    // what it is.
    let base = id.strip_prefix("ft:").unwrap_or(id);
    let base = base.split(':').next().unwrap_or(base);
    !NOT_TEXT.iter().any(|family| base.contains(family))
}

/// Whether a Bedrock model id is one of the family its binding speaks:
/// Anthropic's models (`anthropic.`, perhaps under a routing prefix such as
/// `global.`) on the Messages route, every other model on Responses, on
/// Mantle and runtime alike. Runtime's OpenAI-compatible route serves
/// models from other vendors too (some only there), so none is guessed
/// away by its name; the person deletes what they don't use, and a
/// deleted line stays deleted.
///
/// gpt-oss is listed but refused on the Responses route ("does not support
/// the '/openai/v1/responses' API", docs/BEDROCK.md), so it is offered on
/// neither.
fn bedrock_runs(family: Family, id: &str) -> bool {
    let vendor = |name: &str| id.split('.').any(|part| part == name);
    !id.contains("gpt-oss")
        && match family {
            Family::Anthropic => vendor("anthropic"),
            Family::Responses => !vendor("anthropic"),
        }
}

/// The active system-defined inference profiles of a control-plane page,
/// as listing entries: the id is what a runtime call names as its model.
fn profiles(summaries: Value) -> Value {
    let Value::Array(summaries) = summaries else {
        return Value::Array(Vec::new());
    };
    summaries
        .into_iter()
        .filter(|profile| profile["status"].as_str().is_none_or(|s| s == "ACTIVE"))
        .filter_map(|profile| {
            Some(json!({
                "id": profile["inferenceProfileId"].as_str()?,
                "name": profile["inferenceProfileName"],
                "created": profile["createdAt"],
            }))
        })
        .collect()
}

/// The shapes providers answer with: `data` (OpenAI, Anthropic, OpenRouter,
/// Bedrock Mantle) or `models` (the ChatGPT Codex backend, whose `hide` and
/// `none` entries its own picker leaves out too), with Bedrock runtime's
/// inference profiles read into the same entries by [`profiles`]. Newest
/// first where the provider dates them, since OpenAI's order is arbitrary.
fn parse(listed: &Value) -> Result<Vec<Value>> {
    let number = |entry: &Value, keys: &[&str]| {
        keys.iter()
            .find_map(|key| entry.pointer(key).and_then(Value::as_u64))
    };
    let entries = match (listed["data"].as_array(), listed["models"].as_array()) {
        (Some(data), _) => data,
        (None, Some(models)) => models,
        _ => return Err(Error::with("invalid_provider_response", "model listing")),
    };
    let mut entries: Vec<&Value> = entries.iter().collect();
    // Seconds from OpenAI and Anthropic, RFC 3339 text from AWS.
    entries.sort_by_key(|entry| {
        let created = &entry["created"];
        std::cmp::Reverse((created.as_i64().unwrap_or(i64::MIN), created.as_str()))
    });
    Ok(entries
        .into_iter()
        .filter(|entry| entry["visibility"].as_str().is_none_or(|v| v == "list"))
        // Prefer explicit capabilities. Unknown model names on custom
        // providers are kept; only known hosts use name-based filtering.
        .filter(|entry| {
            entry
                .pointer("/architecture/output_modalities")
                .and_then(Value::as_array)
                .is_none_or(|output| output.iter().any(|mode| mode == "text"))
        })
        .filter_map(|entry| {
            let id = entry["id"].as_str().or(entry["slug"].as_str())?;
            let mut model = json!({"id": id});
            let name = entry["display_name"].as_str().or(entry["name"].as_str());
            if let Some(name) = name.filter(|name| *name != id) {
                model["name"] = name.into();
            }
            if let Some(tokens) = number(
                entry,
                &["/max_input_tokens", "/context_length", "/context_window"],
            ) {
                model["context_tokens"] = tokens.into();
            }
            if let Some(tokens) = number(
                entry,
                &["/max_tokens", "/top_provider/max_completion_tokens"],
            ) {
                model["output_tokens"] = tokens.into();
            }
            Some(model)
        })
        .collect())
}

/// The faster tiers an entry's `service_tiers` names, as Codex's catalog
/// gives them (`{id, name, description}` each, `id` the value a request
/// sends as `service_tier`): `priority`, which Codex also takes as `fast`,
/// and `ultrafast`. Others (`flex`) are slower or not ours and are left out.
/// `None` where the entry names no `service_tiers`: it says nothing.
fn entry_tiers(entry: &Value) -> Option<Tiers> {
    let named = entry["service_tiers"].as_array()?;
    Some(Tiers::of(named.iter().filter_map(
        |tier| match tier["id"].as_str()? {
            "priority" | "fast" => Some(Speed::Fast),
            "ultrafast" => Some(Speed::Ultrafast),
            _ => None,
        },
    )))
}

/// The tiers of every entry that names them.
fn tiers(listed: &Value) -> Tiered {
    let entries = listed["data"].as_array().or(listed["models"].as_array());
    (entries.into_iter().flatten())
        .filter_map(|entry| {
            let id = entry["id"].as_str().or(entry["slug"].as_str())?;
            Some((id.to_owned(), entry_tiers(entry)?))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::parse;
    use crate::{
        codec::Family,
        provider::{Provider, Transport},
    };
    use serde_json::json;

    #[tokio::test]
    async fn a_kept_refusal_counts_against_the_shared_budget() {
        use std::sync::atomic::Ordering;
        let transport = Transport::new(64, 1).unwrap();
        let provider = Provider::new(
            transport.clone(),
            Family::Responses,
            "http://127.0.0.1:1/v1",
            None,
        )
        .unwrap();
        let refused = provider.models().await.unwrap_err();
        let held = transport.listed.load(Ordering::Relaxed);
        assert!(held >= refused.code.len(), "{held}");
        // Asked again, the kept refusal answers and is not counted twice.
        assert_eq!(provider.models().await.unwrap_err(), refused);
        assert_eq!(transport.listed.load(Ordering::Relaxed), held);
        // A provider dropped, as a reload drops one it rebinds, gives its
        // kept answer's bytes back once its last clone goes.
        let clone = provider.clone();
        drop(provider);
        assert_eq!(transport.listed.load(Ordering::Relaxed), held);
        drop(clone);
        assert_eq!(transport.listed.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn a_refused_login_is_asked_again_not_kept() {
        use crate::provider::aws::{Aws, Keys};
        use std::sync::{Arc, atomic::Ordering};
        let transport = Transport::new(64, 1).unwrap();
        let mut keys = Keys::new("A".into(), "S".into(), None);
        keys.expires = Some(std::time::UNIX_EPOCH);
        let aws = Arc::new(Aws::fixed("us-east-1", "bedrock-mantle", keys));
        let provider = Provider::new(
            transport.clone(),
            Family::Responses,
            "https://bedrock-mantle.us-east-1.api.aws/v1/responses",
            None,
        )
        .unwrap()
        .with_aws(aws)
        .unwrap();
        let refused = provider.models().await.unwrap_err();
        assert_eq!(refused.code, "provider_aws_credentials_expired");
        assert!(provider.listing.0.lock().await.is_none());
        assert_eq!(transport.listed.load(Ordering::Relaxed), 0);
    }

    /// A listing that names a model's `service_tiers` is what the model
    /// serves, over the hand-written catalog, for the models it offers; a
    /// bot's `speeds` still go over it; a failed listing keeps the last
    /// answer; a model the listing says nothing of keeps the catalog's.
    #[tokio::test]
    async fn a_listing_that_names_service_tiers_says_what_its_models_serve() {
        use crate::provider::{Speed, Speeds, Tiers};
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1/responses", listener.local_addr().unwrap());
        let body = Arc::new(Mutex::new(Some(
            json!({"models": [
                // A tier the catalog never gave it.
                {"slug": "gpt-6-luna", "visibility": "list",
                 "service_tiers": [{"id": "priority"}, {"id": "ultrafast"}]},
                // Standard only, though the catalog says fast.
                {"slug": "gpt-6-sol", "visibility": "list", "service_tiers": []},
                // `fast` is Codex's other name for priority; flex is not ours.
                {"slug": "gpt-6-astra", "visibility": "list",
                 "service_tiers": [{"id": "fast"}, {"id": "flex"}]},
                // Hidden from the picker: it says nothing.
                {"slug": "gpt-6.1-sol", "visibility": "hide", "service_tiers": []},
                // Says nothing of tiers.
                {"slug": "gpt-5.5", "visibility": "list"}
            ]})
            .to_string(),
        )));
        let serving = body.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let _ = socket.read(&mut [0; 4096]).await;
                let reply = match serving.lock().unwrap().clone() {
                    Some(body) => format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    ),
                    None => "HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".into(),
                };
                let _ = socket.write_all(reply.as_bytes()).await;
            }
        });
        let transport = Transport::new(64, 1).unwrap();
        let provider = Provider::new(transport, Family::Responses, &url, Some("k".into()))
            .unwrap()
            .with_name("openai");
        // Before any listing, the catalog's.
        assert_eq!(provider.tiers("gpt-6-sol"), Tiers::of([Speed::Fast]));
        assert_eq!(provider.tiers("gpt-6-luna"), Tiers::of([Speed::Fast]));
        let listed = provider.models().await.unwrap();
        let listed: serde_json::Value = serde_json::from_str(&listed).unwrap();
        assert_eq!(
            listed,
            json!([
                {"id": "gpt-6-luna"},
                {"id": "gpt-6-sol"},
                {"id": "gpt-6-astra"},
                {"id": "gpt-5.5"}
            ])
        );
        let both = Tiers::of([Speed::Fast, Speed::Ultrafast]);
        assert_eq!(provider.tiers("gpt-6-luna"), both);
        assert_eq!(provider.tiers("gpt-6-sol"), Tiers::NONE);
        assert_eq!(provider.tiers("gpt-6-astra"), Tiers::of([Speed::Fast]));
        assert_eq!(provider.tiers("gpt-6.1-sol"), both);
        assert_eq!(provider.tiers("gpt-5.5"), Tiers::of([Speed::Fast]));
        assert_eq!(
            provider.speeds()["gpt-6-luna"],
            json!(["fast", "ultrafast"])
        );
        assert_eq!(provider.speeds()["gpt-6-sol"], json!([]));
        assert_eq!(provider.speeds()["gpt-5.5"], json!(["fast"]));
        let ultra = provider.clone().with_speed(Some(Speed::Ultrafast));
        assert_eq!(ultra.speed_for("gpt-6-luna"), Some(Speed::Ultrafast));
        let fast = provider.clone().with_speed(Some(Speed::Fast));
        assert_eq!(fast.speed_for("gpt-6-sol"), None);
        // A bot's speeds beat the listing.
        let speeds: Speeds = serde_json::from_value(json!({"openai/gpt-6-sol": ["fast"]})).unwrap();
        let set = provider
            .shaped(None, false, false, Some(Speed::Fast), &speeds)
            .unwrap()
            .into_owned();
        assert_eq!(set.speed_for("gpt-6-sol"), Some(Speed::Fast));
        // A listing that fails, once the kept one expires, keeps what the
        // last one said.
        *body.lock().unwrap() = None;
        provider.listing.0.lock().await.take();
        assert_eq!(
            provider.models().await.unwrap_err().code,
            "provider_http_503"
        );
        assert_eq!(provider.tiers("gpt-6-luna"), both);
        // A listing one reply carries, but not beside its tiers as
        // `speeds`, is answered, and the tiers told last stand.
        let id = |n: usize| format!("synthetic-model-with-a-long-name-{n:06}");
        let entries: Vec<_> = (0..15_000)
            .map(|n| json!({"slug": id(n), "visibility": "list", "service_tiers": [{"id": "priority"}]}))
            .collect();
        *body.lock().unwrap() = Some(json!({"models": entries}).to_string());
        provider.listing.0.lock().await.take();
        let listed = provider.models().await.unwrap();
        assert!(listed.len() <= crate::output::MAX_EVENT);
        assert_eq!(provider.tiers(&id(0)), Tiers::NONE);
        assert_eq!(provider.tiers("gpt-6-luna"), both);
    }

    #[tokio::test]
    async fn a_rejected_key_is_asked_again_not_kept() {
        use std::sync::atomic::Ordering;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let _ = socket.read(&mut [0; 4096]).await;
                let _ = socket
                    .write_all(b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                    .await;
            }
        });
        let transport = Transport::new(64, 1).unwrap();
        let provider =
            Provider::new(transport.clone(), Family::Responses, &url, Some("k".into())).unwrap();
        let refused = provider.models().await.unwrap_err();
        assert_eq!(refused.code, "provider_http_401");
        assert!(provider.listing.0.lock().await.is_none());
        assert_eq!(transport.listed.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn explicit_output_modalities_filter_without_guessing_custom_names() {
        let models = parse(&json!({"data":[
            {"id":"vendor/search"},
            {"id":"vendor/image-chat", "architecture":{"output_modalities":["text","image"]}},
            {"id":"vendor/paint", "architecture":{"output_modalities":["image"]}},
            {"id":"vendor/embed", "architecture":{"output_modalities":[]}}
        ]}))
        .unwrap();
        assert_eq!(
            models,
            [
                json!({"id":"vendor/search"}),
                json!({"id":"vendor/image-chat"})
            ]
        );
    }

    #[test]
    fn openai_offers_only_models_a_turn_can_run() {
        use super::openai_text;
        for id in [
            "gpt-6-luna",
            "gpt-6-sol",
            "o5-mini",
            "gpt-5.6-luna",
            "codex-mini-latest",
            "ft:gpt-4.1:org:customer-search:abc123",
        ] {
            assert!(openai_text(id), "{id}");
        }
        for id in [
            "text-embedding-3-large",
            "tts-1-hd",
            "whisper-1",
            "gpt-4o-transcribe",
            "gpt-realtime",
            "gpt-audio",
            "dall-e-3",
            "gpt-image-1",
            "omni-moderation-latest",
            "davinci-002",
            "babbage-002",
            "sora-2",
            "gpt-4o-search-preview",
            "ft:babbage-002:org:chat:abc123",
        ] {
            assert!(!openai_text(id), "{id}");
        }
    }

    #[test]
    fn bedrock_offers_each_binding_only_its_own_family() {
        use super::bedrock_runs;
        let mantle = bedrock_runs;
        assert!(mantle(Family::Anthropic, "anthropic.claude-sonnet-5"));
        assert!(mantle(
            Family::Anthropic,
            "global.anthropic.claude-sonnet-5"
        ));
        assert!(!mantle(Family::Anthropic, "openai.gpt-6-luna"));
        assert!(mantle(Family::Responses, "openai.gpt-6-luna"));
        assert!(mantle(Family::Responses, "qwen.qwen3-coder-480b"));
        assert!(!mantle(Family::Responses, "anthropic.claude-sonnet-5"));
        assert!(!mantle(Family::Responses, "openai.gpt-oss-20b"));
        assert!(!mantle(Family::Anthropic, "openai.gpt-oss-120b"));
        // Runtime's OpenAI-compatible route serves other vendors too.
        let runtime = bedrock_runs;
        assert!(runtime(
            Family::Anthropic,
            "global.anthropic.claude-opus-5-5"
        ));
        assert!(runtime(Family::Responses, "us.openai.gpt-6-luna"));
        assert!(runtime(Family::Responses, "us.xai.grok-4-7"));
        assert!(!runtime(Family::Anthropic, "global.openai.gpt-6-luna"));
        assert!(!runtime(
            Family::Responses,
            "global.anthropic.claude-opus-5-5"
        ));
    }

    #[test]
    fn runtime_lists_its_active_inference_profiles_newest_first() {
        use super::profiles;
        let page = json!([
            {"inferenceProfileId": "global.anthropic.claude-sonnet-5", "inferenceProfileName": "Global Claude Sonnet 5", "status": "ACTIVE", "createdAt": "2026-06-01T00:00:00Z"},
            {"inferenceProfileId": "global.anthropic.claude-opus-5-5", "inferenceProfileName": "Global Claude Opus 5.5", "status": "ACTIVE", "createdAt": "2026-09-01T00:00:00Z"},
            {"inferenceProfileId": "us.anthropic.claude-old", "status": "INACTIVE"},
            {"inferenceProfileName": "no id"}
        ]);
        let models = parse(&json!({"data": profiles(page)})).unwrap();
        assert_eq!(
            models,
            [
                json!({"id": "global.anthropic.claude-opus-5-5", "name": "Global Claude Opus 5.5"}),
                json!({"id": "global.anthropic.claude-sonnet-5", "name": "Global Claude Sonnet 5"}),
            ]
        );
    }

    #[test]
    fn each_listing_sits_where_its_provider_serves_it() {
        let transport = Transport::new(64, 1).unwrap();
        let dir = crate::provider::login::tests::temp("models-login");
        let path = dir.join("chatgpt.json");
        crate::provider::login::tests::save(&path, "synthetic-token");
        let login = std::sync::Arc::new(crate::provider::login::Login::open(&path).unwrap());
        let chatgpt = Provider::new(
            transport.clone(),
            Family::Responses,
            "https://api.openai.com/v1",
            None,
        )
        .unwrap()
        .with_login(login)
        .unwrap();
        // The plan lists what the signed-in account may run, at the API's own listing.
        assert_eq!(
            chatgpt.models_url().as_str(),
            "https://api.openai.com/v1/models"
        );
        std::fs::remove_dir_all(&dir).unwrap();
        let url = |family, base: &str| {
            Provider::new(transport.clone(), family, base, None)
                .unwrap()
                .models_url()
                .to_string()
        };
        assert_eq!(
            url(Family::Responses, "https://api.openai.com/v1"),
            "https://api.openai.com/v1/models"
        );
        assert_eq!(
            url(Family::Anthropic, "https://api.anthropic.com/v1"),
            "https://api.anthropic.com/v1/models?limit=1000"
        );
        for family in [Family::Responses, Family::Anthropic] {
            let route = match family {
                Family::Responses => "openai",
                Family::Anthropic => "anthropic",
            };
            let mantle = format!("https://bedrock-mantle.us-east-1.api.aws/{route}/v1");
            assert_eq!(
                url(family, &mantle).split('?').next().unwrap(),
                "https://bedrock-mantle.us-east-1.api.aws/v1/models"
            );
            let runtime = format!("https://bedrock-runtime.us-west-2.amazonaws.com/{route}/v1");
            assert_eq!(
                url(family, &runtime),
                "https://bedrock.us-west-2.amazonaws.com/inference-profiles?maxResults=1000&typeEquals=SYSTEM_DEFINED"
            );
        }
    }

    #[test]
    fn each_provider_shape_reads_as_ids_with_what_it_says_about_them() {
        let anthropic = json!({"data":[{"type":"model","id":"claude-sonnet-5",
            "display_name":"Claude Sonnet 5","max_input_tokens":1000000,"max_tokens":128000}],
            "has_more":false});
        assert_eq!(
            parse(&anthropic).unwrap(),
            [json!({"id":"claude-sonnet-5","name":"Claude Sonnet 5",
                "context_tokens":1000000,"output_tokens":128000})]
        );
        let openai = json!({"object":"list","data":[
            {"id":"gpt-5.6-luna","object":"model","created":1,"owned_by":"openai"},
            {"id":"gpt-6-luna","object":"model","created":2,"owned_by":"openai"}]});
        assert_eq!(
            parse(&openai).unwrap(),
            [json!({"id":"gpt-6-luna"}), json!({"id":"gpt-5.6-luna"})]
        );
        let openrouter = json!({"data":[{"id":"vendor/model","name":"Vendor: Model",
            "context_length":200000,"top_provider":{"max_completion_tokens":64000}}]});
        assert_eq!(
            parse(&openrouter).unwrap(),
            [json!({"id":"vendor/model","name":"Vendor: Model",
                "context_tokens":200000,"output_tokens":64000})]
        );
        let codex = json!({"models":[
            {"slug":"gpt-6-luna","display_name":"GPT-6-Luna","context_window":272000,"visibility":"list"},
            {"slug":"internal","display_name":"Internal","visibility":"hide"}]});
        assert_eq!(
            parse(&codex).unwrap(),
            [json!({"id":"gpt-6-luna","name":"GPT-6-Luna","context_tokens":272000})]
        );
        assert_eq!(
            parse(&json!({"error":"x"})).unwrap_err().code,
            "invalid_provider_response"
        );
    }

    #[tokio::test]
    async fn models_listing_decompresses_gzip_and_zstd_responses() {
        use std::io::Write;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let raw_json = serde_json::to_vec(&json!({
            "object": "list",
            "data": (0..30).map(|i| json!({
                "id": format!("model-{i:02}"),
                "object": "model",
                "created": i,
                "owned_by": "synthetic"
            })).collect::<Vec<_>>()
        }))
        .unwrap();

        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&raw_json).unwrap();
        let gzip_bytes = gz.finish().unwrap();
        let zstd_bytes = zstd::stream::encode_all(&raw_json[..], 3).unwrap();
        assert!(gzip_bytes.len() < raw_json.len());
        assert!(zstd_bytes.len() < raw_json.len());

        for (encoding, wire) in [("gzip", gzip_bytes), ("zstd", zstd_bytes)] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                loop {
                    let mut tmp = [0u8; 4096];
                    let n = socket.read(&mut tmp).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let lower = String::from_utf8_lossy(&buf).to_ascii_lowercase();
                let accept = lower
                    .lines()
                    .find_map(|l| l.strip_prefix("accept-encoding:"))
                    .expect("Accept-Encoding header");
                assert!(accept.contains(encoding), "{accept}");
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-encoding: {encoding}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    wire.len()
                );
                socket.write_all(head.as_bytes()).await.unwrap();
                socket.write_all(&wire).await.unwrap();
            });

            let transport = Transport::new(64, 1).unwrap();
            let provider = Provider::new(
                transport,
                Family::Responses,
                &format!("http://{addr}/v1"),
                Some("k".into()),
            )
            .unwrap();
            let listed = provider.models().await.unwrap();
            let parsed: Vec<serde_json::Value> = serde_json::from_str(&listed).unwrap();
            assert_eq!(parsed.len(), 30);
            assert_eq!(parsed[0]["id"], "model-29");
        }
    }
}
