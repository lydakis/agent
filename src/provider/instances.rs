//! Several instances of one provider: accounts that serve the same models
//! (an AWS profile each, an API key each, a ChatGPT login each), bound
//! under one name and spread among the bots that use it, as LiteLLM's
//! router spreads a model's deployments with session affinity and
//! OpenRouter keeps a conversation on the endpoint that holds its cache.
//!
//! Each instance is a [`Provider`] of its own, with its own credential,
//! pools, cooldowns, sockets and sign-in. A bot's calls go to the first
//! instance in the order its cache key ranks them by rendezvous hashing:
//! a bot stays where its prompt cache was written. While a refusal closes
//! that one for the model, its calls go to the next in its order that
//! would take them at once, and come back once it opens. When none would,
//! a call waits at the first, as it would on one. Adding or removing an
//! instance moves only the bots that ranked it first.
use super::Provider;
use crate::{Error, Result};
use serde_json::{Value, json};
use std::{borrow::Cow, collections::HashMap, sync::Mutex, time::Duration};

/// The instances of one provider name, the first of which the name's
/// provider stands for when nothing picks another.
pub struct Instances {
    each: Box<[Instance]>,
    /// The bots whose last call went elsewhere than their first instance,
    /// and where: a bot back home leaves it.
    away: Mutex<HashMap<Box<str>, usize>>,
}

struct Instance {
    provider: Provider,
    /// `NAME@ACCOUNT`, or the bare name for one that names no account.
    name: Box<str>,
    /// What rendezvous hashing ranks it by: its name's hash.
    seed: u64,
    /// The code of the refusal that last closed one of its pools.
    closed_by: Mutex<Option<Box<str>>>,
}

impl Instance {
    fn new(name: String, provider: Provider) -> Self {
        Instance {
            seed: hash(name.as_bytes()),
            name: name.into(),
            provider,
            closed_by: Mutex::default(),
        }
    }
}

/// A bot's calls went to another instance than its last: from and to by
/// name, and, when it left one a refusal had closed, that refusal's code.
#[derive(Debug, PartialEq, Eq)]
pub struct Moved {
    pub from: Box<str>,
    pub to: Box<str>,
    pub error: Option<Box<str>>,
}

impl Provider {
    /// One provider over `instances`, each bound by itself and named as
    /// its spec names it: itself, when there is one. They serve the same
    /// API family over the same transport, and share the first one's
    /// model listing, since they serve the same models.
    pub fn over(instances: Vec<(String, Provider)>) -> Result<Self> {
        let mut instances = instances.into_iter().peekable();
        let Some((name, head)) = instances.next() else {
            return Err(Error::new("no_providers"));
        };
        if instances.peek().is_none() {
            return Ok(head);
        }
        let mut each = vec![Instance::new(name, head)];
        for (name, provider) in instances {
            let head = &each[0];
            if provider.family != head.provider.family
                || provider.sockets.is_some() != head.provider.sockets.is_some()
            {
                return Err(Error::with(
                    "invalid_provider_spec",
                    format!(
                        "{name} speaks another API or transport than {}: a provider's instances serve the same",
                        head.name
                    ),
                ));
            }
            let listing = head.provider.listing.clone();
            each.push(Instance::new(
                name,
                Provider {
                    listing,
                    ..provider
                },
            ));
        }
        let instances = std::sync::Arc::new(Instances {
            each: each.into(),
            away: Mutex::default(),
        });
        Ok(Provider {
            instances: Some(instances.clone()),
            at: 0,
            ..instances.each[0].provider.clone()
        })
    }

    /// The instance this provider calls on, by name, when it has several.
    pub fn instance_name(&self) -> Option<&str> {
        Some(&self.instances.as_ref()?.each[self.at].name)
    }

    /// Each instance, as bound, by name: what a reload keeps of the ones
    /// whose spec is unchanged.
    pub fn bound_instances(&self) -> Vec<(&str, &Provider)> {
        match &self.instances {
            Some(instances) => (instances.each.iter())
                .map(|one| (&*one.name, &one.provider))
                .collect(),
            None => Vec::new(),
        }
    }

    /// The AWS signer of each instance that has one.
    pub fn signers(&self) -> Vec<std::sync::Arc<super::aws::Aws>> {
        match &self.instances {
            Some(all) => (all.each.iter())
                .filter_map(|one| one.provider.aws.clone())
                .collect(),
            None => self.aws.iter().cloned().collect(),
        }
    }

    /// This provider on the instance a bot whose cache key is `key` calls
    /// `model` on now, as [`Self::choose`] picks it. Borrowed when that is
    /// this one.
    pub fn instance_for(&self, key: &str, model: &str) -> Cow<'_, Self> {
        match &self.instances {
            None => Cow::Borrowed(self),
            Some(_) => self.on(self.choose(key, model).0),
        }
    }

    /// [`Self::instance_for`] for `bot`'s own call, and how it moved when
    /// its last call went to another instance.
    pub fn instance(&self, bot: &str, key: &str, model: &str) -> (Cow<'_, Self>, Option<Moved>) {
        let Some(instances) = &self.instances else {
            return (Cow::Borrowed(self), None);
        };
        let (to, home) = self.choose(key, model);
        let mut away = instances.away.lock().unwrap();
        let from = away.get(bot).copied().unwrap_or(home);
        match to == home {
            true => away.remove(bot),
            false => away.insert(bot.into(), to),
        };
        drop(away);
        let moved = (from != to).then(|| {
            let left = &instances.each[from];
            // One socket per bot: the one it leaves closes.
            if let Some(sockets) = &left.provider.sockets {
                sockets.forget(bot);
            }
            let closed = self.blocked_on(&left.provider, model).is_some();
            Moved {
                from: left.name.clone(),
                to: instances.each[to].name.clone(),
                error: closed
                    .then(|| left.closed_by.lock().unwrap().clone())
                    .flatten(),
            }
        });
        (self.on(to), moved)
    }

    /// Where a call refused here would go at once, by name, when that is
    /// another instance than this one.
    pub fn elsewhere(&self, key: &str, model: &str) -> Option<&str> {
        let instances = self.instances.as_ref()?;
        let (to, _) = self.choose(key, model);
        (to != self.at
            && self
                .blocked_on(&instances.each[to].provider, model)
                .is_none())
        .then(|| &*instances.each[to].name)
    }

    /// How much longer a rate limit closes `model` on every instance, if it
    /// does: on one, its pool's block; on several, none while any is open,
    /// else until the first opens.
    pub fn closed_for(&self, model: &str) -> Option<Duration> {
        let Some(instances) = &self.instances else {
            return self.blocked_for(model);
        };
        (instances.each.iter())
            .map(|one| self.blocked_on(&one.provider, model))
            .try_fold(Duration::MAX, |soonest, left| Some(soonest.min(left?)))
    }

    /// A call here was refused with `code`, which closed its pool: kept to
    /// say why its bots move.
    pub(super) fn closed_by(&self, code: &str) {
        if let Some(instances) = &self.instances {
            *instances.each[self.at].closed_by.lock().unwrap() = Some(code.into());
        }
    }

    /// Every instance's pools, for `stats`, by name.
    pub(super) fn instances_status(&self) -> Option<Value> {
        let instances = self.instances.as_ref()?;
        let each: serde_json::Map<String, Value> = (instances.each.iter())
            .map(|one| (one.name.to_string(), one.provider.own_status()))
            .collect();
        Some(json!({"instances": each, "away": instances.away.lock().unwrap().len()}))
    }

    /// Each instance this provider stands for: itself alone, or every one.
    pub(super) fn each_instance(&self) -> impl Iterator<Item = &Provider> {
        let all = self.instances.as_ref().map(|instances| &instances.each[..]);
        let (one, all) = match all {
            Some(all) => (None, all),
            None => (Some(self), &[][..]),
        };
        one.into_iter().chain(all.iter().map(|one| &one.provider))
    }

    /// `bot` is gone: no instance keeps where it went.
    pub(super) fn forget_instance(&self, bot: &str) {
        if let Some(instances) = &self.instances {
            instances.away.lock().unwrap().remove(bot);
        }
    }

    /// The instance `key` takes for `model`, and its first: the first while
    /// no refusal closes it, else the next in the key's order that would
    /// take the call at once, else the first, to wait there. A move to an
    /// instance that would only park the call costs the wait there and a
    /// prompt cache written twice.
    fn choose(&self, key: &str, model: &str) -> (usize, usize) {
        let instances = self.instances.as_ref().expect("several instances");
        let ranked = rank(instances, key);
        let home = ranked[0];
        let pool = |at: usize| self.pool_on(&instances.each[at].provider, model);
        let to = match pool(home).blocked_for() {
            None => home,
            Some(_) => (ranked[1..].iter().copied())
                .find(|&at| pool(at).takes_now())
                .unwrap_or(home),
        };
        (to, home)
    }

    /// How much longer the pool a call to `model` would go to on instance
    /// `one` stays closed.
    fn blocked_on(&self, one: &Provider, model: &str) -> Option<Duration> {
        self.pool_on(one, model).blocked_for()
    }

    /// The pool a call to `model` would go to on instance `one`: its faster
    /// tier's, or standard's while that instance's faster tier cools down,
    /// as the call would then go.
    fn pool_on(&self, one: &Provider, model: &str) -> std::sync::Arc<super::pace::Pace> {
        let cooled =
            (self.speed_for(model)).is_some_and(|speed| one.cooling.left(model, speed).is_some());
        let pool = match cooled {
            true => self.family.pool_key(model),
            false => self.pool_key(model),
        };
        one.pools.get(&pool)
    }

    /// This provider, as a bot shaped it, on instance `at`.
    fn on(&self, at: usize) -> Cow<'_, Self> {
        if at == self.at {
            return Cow::Borrowed(self);
        }
        let instances = self.instances.as_ref().expect("several instances");
        let base = &instances.each[at].provider;
        Cow::Owned(Provider {
            instances: self.instances.clone(),
            at,
            name: self.name.clone(),
            max_output_tokens: self.max_output_tokens,
            stall_timeout: self.stall_timeout,
            cache_hour: self.cache_hour,
            cache_half_day: self.cache_half_day && base.takes_cache_half_day(),
            speed: self.speed,
            speeds: self.speeds.clone(),
            ..base.clone()
        })
    }
}

/// `instances` in the order `key` ranks them: highest rendezvous weight
/// first, ties by place.
fn rank(instances: &Instances, key: &str) -> Vec<usize> {
    let key = hash(key.as_bytes());
    let mut ranked: Vec<(u64, usize)> = (instances.each.iter().enumerate())
        .map(|(at, one)| (mix(key ^ one.seed), at))
        .collect();
    ranked.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    ranked.into_iter().map(|(_, at)| at).collect()
}

/// FNV-1a over `bytes`: stable across builds and platforms, so a restart
/// keeps every bot's order.
fn hash(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// SplitMix64's finalizer: spreads a combined hash over every bit.
fn mix(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{codec::Family, provider::Transport};

    fn instances(names: &[&str]) -> Provider {
        let transport = Transport::new(0, 1).unwrap();
        let each = (names.iter())
            .map(|name| {
                let provider = Provider::new(
                    transport.clone(),
                    Family::Responses,
                    "http://127.0.0.1:1/v1",
                    Some((*name).to_owned()),
                )
                .unwrap()
                .with_name("openai");
                ((*name).to_owned(), provider)
            })
            .collect();
        Provider::over(each).unwrap()
    }

    fn close(provider: &Provider, name: &str, model: &str, for_: Duration) {
        let (_, one) = (provider.bound_instances().into_iter())
            .find(|(bound, _)| *bound == name)
            .unwrap();
        one.pools.get(&provider.pool_key(model)).limited(Some(for_));
    }

    /// One instance is the provider itself, and picks cost nothing.
    #[test]
    fn one_instance_is_the_provider_itself() {
        let one = instances(&["openai"]);
        assert!(one.instances.is_none());
        assert!(matches!(one.instance_for("k", "m"), Cow::Borrowed(_)));
        assert_eq!(one.instance("Bob", "k", "m").1, None);
        assert_eq!(one.elsewhere("k", "m"), None);
        assert_eq!(one.instance_name(), None);
    }

    /// A key keeps its order across builds, and an instance added takes
    /// only the keys that rank it first: the rest keep theirs.
    #[test]
    fn a_key_keeps_its_instance_and_one_added_takes_only_its_share() {
        let three = instances(&["openai@A", "openai@B", "openai@C"]);
        let four = instances(&["openai@A", "openai@B", "openai@C", "openai@D"]);
        let on = |provider: &Provider, key: &str| {
            provider
                .instance_for(key, "m")
                .instance_name()
                .unwrap()
                .to_owned()
        };
        let keys: Vec<String> = (0..2000).map(|n| format!("store-{n}")).collect();
        let mut counts = HashMap::<String, usize>::new();
        for key in &keys {
            let (before, after) = (on(&three, key), on(&four, key));
            assert!(
                after == before || after == "openai@D",
                "{key}: {before} -> {after}"
            );
            *counts.entry(after).or_default() += 1;
        }
        // Spread about evenly: a quarter each, give or take.
        for name in ["openai@A", "openai@B", "openai@C", "openai@D"] {
            assert!((400..600).contains(&counts[name]), "{name}: {counts:?}");
        }
        // The same key ranks the same however the list is ordered.
        let reordered = instances(&["openai@C", "openai@A", "openai@B"]);
        for key in &keys[..200] {
            assert_eq!(on(&three, key), on(&reordered, key));
        }
    }

    /// A bot leaves an instance a refusal closed for the next in its order,
    /// says so once with the refusal's code, and goes back once it opens.
    #[tokio::test(start_paused = true)]
    async fn a_bot_moves_while_its_instance_is_closed_and_comes_back() {
        let provider = instances(&["openai@A", "openai@B", "openai@C"]);
        let key = "store-1";
        let home = provider
            .instance_for(key, "m")
            .instance_name()
            .unwrap()
            .to_owned();
        let (on, moved) = provider.instance("Bob", key, "m");
        assert_eq!((on.instance_name(), moved), (Some(home.as_str()), None));
        // Refused at home: the call would go elsewhere at once.
        close(&provider, &home, "m", Duration::from_secs(30));
        on.closed_by("provider_http_429");
        let next = on.elsewhere(key, "m").unwrap().to_owned();
        assert_ne!(next, home);
        assert_eq!(provider.closed_for("m"), None);
        let (there, moved) = provider.instance("Bob", key, "m");
        assert_eq!(there.instance_name(), Some(next.as_str()));
        assert_eq!(
            moved,
            Some(Moved {
                from: home.clone().into(),
                to: next.clone().into(),
                error: Some("provider_http_429".into()),
            })
        );
        // It stays there quietly, and other models are not closed.
        assert_eq!(provider.instance("Bob", key, "m").1, None);
        assert_eq!(
            provider.instance_for(key, "other").instance_name(),
            Some(home.as_str())
        );
        // Every instance closed: the one that opens first, and the provider
        // is closed until then.
        for name in ["openai@A", "openai@B", "openai@C"] {
            if name != home {
                close(&provider, name, "m", Duration::from_secs(60));
            }
        }
        assert_eq!(there.elsewhere(key, "m"), None);
        assert_eq!(provider.closed_for("m"), Some(Duration::from_secs(30)));
        assert_eq!(
            provider.instance_for(key, "m").instance_name(),
            Some(home.as_str())
        );
        // Home opens again: back with no refusal to name.
        tokio::time::advance(Duration::from_secs(31)).await;
        let (back, moved) = provider.instance("Bob", key, "m");
        assert_eq!(back.instance_name(), Some(home.as_str()));
        let moved = moved.unwrap();
        assert_eq!((&*moved.to, moved.error), (home.as_str(), None));
        assert!(
            provider
                .instances
                .as_ref()
                .unwrap()
                .away
                .lock()
                .unwrap()
                .is_empty()
        );
    }

    /// A bot whose home is closed moves only to an instance that would take
    /// its call at once: one whose ramp has no place free would park it
    /// there, so it waits at home instead, and moves once a place frees.
    #[tokio::test(start_paused = true)]
    async fn a_bot_moves_only_to_an_instance_that_takes_its_call_at_once() {
        let provider = instances(&["openai@A", "openai@B"]);
        let key = "store-1";
        let home = provider
            .instance_for(key, "m")
            .instance_name()
            .unwrap()
            .to_owned();
        let other = ["openai@A", "openai@B"]
            .into_iter()
            .find(|name| *name != home)
            .unwrap();
        // The other was refused a while ago and ramps back a call at a
        // time: its one place is taken.
        let (_, one) = (provider.bound_instances().into_iter())
            .find(|(bound, _)| *bound == other)
            .unwrap();
        let pool = one.pools.get(&provider.pool_key("m"));
        pool.limited(None);
        tokio::time::advance(Duration::from_secs(2)).await;
        let flying = pool.acquire(10, &mut None).await.unwrap();
        assert!(!pool.takes_now());
        // Home refused: the bot stays, and the call goes nowhere else.
        close(&provider, &home, "m", Duration::from_secs(30));
        let (on, moved) = provider.instance("Bob", key, "m");
        assert_eq!((on.instance_name(), moved), (Some(home.as_str()), None));
        assert_eq!(on.elsewhere(key, "m"), None);
        // A place frees: it would go at once, so the bot moves.
        drop(flying);
        assert!(pool.takes_now());
        assert_eq!(on.elsewhere(key, "m"), Some(other));
        assert_eq!(
            provider.instance("Bob", key, "m").0.instance_name(),
            Some(other)
        );
    }

    /// A fast bot's call is placed by the tier it would go at: one that
    /// fell back to standard by the standard pools, and a fresh one at
    /// standard where that instance's faster tier cools down.
    #[test]
    fn a_call_is_placed_by_the_tier_it_goes_at() {
        let model = "claude-opus-5-5";
        let fast = || {
            let transport = Transport::new(0, 1).unwrap();
            let each = ["anthropic@A", "anthropic@B"]
                .map(|name| {
                    let provider =
                        Provider::new(transport.clone(), Family::Anthropic, "http://h/v1", None)
                            .unwrap()
                            .with_name("anthropic");
                    (name.to_owned(), provider)
                })
                .into();
            Provider::over(each)
                .unwrap()
                .shaped(
                    None,
                    false,
                    false,
                    Some(super::super::Speed::Fast),
                    &Default::default(),
                )
                .unwrap()
                .into_owned()
        };
        let on = |provider: &Provider| {
            provider
                .instance_for("k", model)
                .instance_name()
                .unwrap()
                .to_owned()
        };
        // Home's fast pool closed: a fast call moves, one at standard stays.
        let provider = fast();
        assert!(provider.speed_for(model).is_some());
        let home = on(&provider);
        close(&provider, &home, model, Duration::from_secs(30));
        assert_ne!(on(&provider), home);
        assert_eq!(on(&provider.at_standard()), home);
        // Home's standard pool closed: a fast call stays, until home's
        // faster tier cools down and the call would go at standard there.
        let provider = fast();
        let (_, one) = (provider.bound_instances().into_iter())
            .find(|(bound, _)| *bound == home)
            .unwrap();
        let standard = provider.at_standard().pool_key(model);
        one.pools
            .get(&standard)
            .limited(Some(Duration::from_secs(30)));
        assert_eq!(on(&provider), home);
        one.cooling.cool(
            model,
            super::super::Speed::Fast,
            Some(Duration::from_secs(60)),
            |_| Duration::ZERO,
        );
        assert_ne!(on(&provider), home);
    }

    /// A picked instance keeps the bot's shape and its own account.
    #[test]
    fn a_picked_instance_keeps_the_bots_shape_and_its_own_key() {
        let shaped = instances(&["openai@A", "openai@B"])
            .shaped(
                Some(4096),
                false,
                true,
                Some(super::super::Speed::Fast),
                &Default::default(),
            )
            .unwrap()
            .into_owned();
        for key in (0..20).map(|n| format!("k{n}")) {
            let on = shaped.instance_for(&key, "m");
            let name = on.instance_name().unwrap();
            // Each instance here is keyed with its own name.
            assert_eq!(on.key.as_deref(), Some(name));
            assert_eq!(on.max_output_tokens, Some(4096));
            assert!(on.cache_half_day);
            assert_eq!(on.speed, Some(super::super::Speed::Fast));
        }
    }

    /// Instances of one name speak one API over one transport.
    #[test]
    fn instances_speak_one_api() {
        let transport = Transport::new(0, 1).unwrap();
        let responses =
            Provider::new(transport.clone(), Family::Responses, "http://h/v1", None).unwrap();
        let anthropic = Provider::new(transport, Family::Anthropic, "http://h/v1", None).unwrap();
        let refused = Provider::over(vec![("p@A".into(), responses), ("p@B".into(), anthropic)]);
        assert_eq!(refused.err().unwrap().code, "invalid_provider_spec");
    }

    /// `stats` shows each instance's pools by name, and how many bots are
    /// away from their first.
    #[test]
    fn stats_show_each_instance() {
        let provider = instances(&["openai@A", "openai@B"]);
        let status = provider.status();
        assert!(status["instances"]["openai@A"]["pools"].is_object());
        assert!(status["instances"]["openai@B"]["pools"].is_object());
        assert_eq!(status["away"], 0);
    }
}
