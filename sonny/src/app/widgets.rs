//! Resolve agent-authored notes on the machine where their files, sources
//! and tasks live. Use the terminal's task view and template evaluator.
use super::*;
use crate::{margin::Body, template};
use std::{path::PathBuf, sync::Arc};

pub(super) async fn render(client: &Client, agent: &Value) -> Result<(Vec<Value>, bool), String> {
    let bot = agent["name"].as_str().ok_or("Missing agent")?;
    let mut notes = margin::Margin::default();
    let ready = notes
        .bring(
            margin::relations(client, bot, None)
                .await
                .ok_or("Could not load margin")?,
        )
        .is_some();
    for (note, other, id) in notes.references() {
        let mut reference = margin::Reference::default();
        crate::read_reference(client, &other, &id, &mut reference).await;
        if let Some((title, body, folder)) = reference.shown() {
            notes.resolved(&note, title, body, folder);
        }
    }
    let notes = notes.notes().to_vec();
    if notes.is_empty() {
        return Ok((vec![], ready));
    }
    let mut tasks = vec![];
    if notes.iter().any(|n| reads_tasks(&n.body)) {
        let project = agent["project"]
            .as_str()
            .ok_or("Missing project")?
            .to_string();
        let scope = crate::background::Scope {
            glob: format!("{project}.*"),
            project,
            lead: if agent["lead"] == true {
                bot
            } else {
                agent["owner"].as_str().unwrap_or(bot)
            }
            .into(),
        };
        let view = crate::StatusView {
            bot,
            asks: &[],
            approvals: &[],
            turn_model: None,
            places: Default::default(),
            aside: &|_| false,
            details: true,
            fill: false,
            readers: None,
            held: None,
            waiting: None,
        };
        let mut read = crate::read_status(
            client,
            crate::STORE.get().ok_or("Missing store")?,
            scope,
            &Default::default(),
            &mut Default::default(),
            &mut Default::default(),
            view,
        )
        .await?;
        tasks = crate::status::tasks(&mut read.rows);
    }
    let folder = PathBuf::from(agent["folder"].as_str().unwrap_or_default());
    tokio::task::spawn_blocking(move||{
        let data=template::Data{store:crate::STORE.get().cloned(),sources:template::configured_sources(),folder,tasks:Arc::new(tasks),now:crate::now_ms() as i64/1000};
        let widgets=notes.iter().map(|note|{
            let body=body(&note.body,&data).unwrap_or_else(|e|format!("Unavailable · {e}"));
            json!({"title":note.title,"kind":note.kind.name(),"body":body,"opens":note.opens,"live":!matches!(note.body,Body::Markdown(_))})
        }).collect();
        (widgets,ready)
    }).await.map_err(|e|e.to_string())
}

/// Whether the note calls `tasks()` or `task()`, as the terminal reads it.
fn reads_tasks(note: &Body) -> bool {
    match note {
        Body::Template(text) => template::named(text).1,
        Body::From {
            shown: Some(value), ..
        } => reads_tasks(value),
        _ => false,
    }
}

fn body(note: &Body, data: &template::Data) -> Result<String, String> {
    match note {
        Body::Markdown(text) | Body::Read { text, .. } => Ok(text.clone()),
        Body::File(path) => margin::read(&data.folder.join(path), &[]),
        Body::Template(text) => template::render(text, data).0,
        Body::From {
            shown: Some(value),
            folder,
            ..
        } => {
            let mut source = data.clone();
            if let Some(path) = folder {
                source.folder = path.into();
            }
            body(value, &source)
        }
        Body::From { .. } => Err("Waiting for the referenced note".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn task_and_tasks_both_read_the_task_list() {
        for text in ["{{ tasks() | length }}", "{{ task('review').status }}"] {
            assert!(reads_tasks(&Body::Template(text.into())), "{text}");
        }
        assert!(!reads_tasks(&Body::Template("my tasks: {{ 1 }}".into())));
    }
}
