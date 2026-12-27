//! Turns held on an AWS sign-in go again once it is back. The sign-in is
//! made outside the daemon, by whatever gives the AWS CLI its keys, and a
//! hold's own wait grows to an hour, so while a turn is held on one the
//! daemon asks each signer that is out for keys once a minute: one AWS CLI
//! run a profile, no turn and no model call. Nothing runs when no turn is
//! held on one.
use agent_runtime::{
    provider::{
        Provider,
        aws::{Aws, Start, signed_out},
    },
    store::Store,
};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::{task::JoinSet, time::Instant};

/// How often the sign-ins that are out are looked at.
const EVERY: Duration = Duration::from_secs(60);

#[derive(Default)]
pub struct SignIns {
    /// When to look next.
    due: Option<Instant>,
    looking: JoinSet<Found>,
    /// When to say again that one is back.
    again: Option<Instant>,
}

/// What a look came to.
enum Found {
    /// No turn is held on a sign-in any more.
    NoneHeld,
    /// None is back; when the look began.
    Out(Instant),
    Back,
}

impl SignIns {
    /// A turn is held on a sign-in: look within a minute.
    pub fn look(&mut self) {
        self.due.get_or_insert_with(|| Instant::now() + EVERY);
    }

    /// Say again at `at` that a sign-in is back.
    pub fn say_again(&mut self, at: Instant) {
        self.again = Some(at);
    }

    /// Waits until a sign-in that was out is back, looking as looks come
    /// due. Dropped at any point, it goes on from there when called again.
    pub async fn back(&mut self, store: &Store, providers: &HashMap<String, Provider>) {
        loop {
            if let Some(at) = self.again {
                tokio::time::sleep_until(at).await;
                self.again = None;
                return;
            }
            if let Some(found) = self.looking.join_next().await {
                match found {
                    Ok(Found::Back) => return,
                    Ok(Found::NoneHeld) => {}
                    Ok(Found::Out(began)) => self.due = Some(began + EVERY),
                    Err(_) => self.look(),
                }
                continue;
            }
            let Some(due) = self.due else {
                return std::future::pending().await;
            };
            tokio::time::sleep_until(due).await;
            self.due = None;
            let signers = providers.values().flat_map(Provider::signers).collect();
            self.looking.spawn(look(store.clone(), signers));
        }
    }
}

async fn look(store: Store, signers: Vec<Arc<Aws>>) -> Found {
    let began = Instant::now();
    // A store that cannot say has the sign-ins looked at all the same.
    if let Ok(held) = store.read("held", |db| db.held(0, 1, None)).await
        && let Some(causes) = held["causes"].as_array()
        && !(causes.iter()).any(|cause| cause["code"].as_str().is_some_and(signed_out))
    {
        return Found::NoneHeld;
    }
    let asked = Start::new();
    let looks = signers.iter().map(|aws| aws.back(&asked));
    match futures_util::future::join_all(looks).await.contains(&true) {
        true => Found::Back,
        false => Found::Out(began),
    }
}
