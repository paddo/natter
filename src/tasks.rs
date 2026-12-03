use anyhow::{bail, Result};
use reqwest::blocking::Client;
use serde::Deserialize;
use std::collections::HashSet;

use crate::graph::{check, encode, graph_token, local_tz, one_line, only_graph, path_id, GRAPH};

#[derive(Deserialize)]
struct ListPage {
    value: Vec<TodoList>,
    #[serde(rename = "@odata.nextLink")]
    next: Option<String>,
}

#[derive(Deserialize)]
struct TodoList {
    id: String,
    #[serde(rename = "displayName")]
    display_name: Option<String>,
    #[serde(rename = "wellknownListName")]
    wellknown: Option<String>,
}

#[derive(Deserialize)]
struct TaskPage {
    value: Vec<Task>,
    #[serde(rename = "@odata.nextLink")]
    next: Option<String>,
}

#[derive(Deserialize)]
struct Task {
    id: String,
    title: Option<String>,
    status: Option<String>,
    #[serde(rename = "dueDateTime")]
    due: Option<Due>,
}

#[derive(Deserialize)]
struct Due {
    #[serde(rename = "dateTime")]
    date_time: Option<String>,
}

fn all_lists(client: &Client, token: &str) -> Result<Vec<TodoList>> {
    let mut url = format!("{GRAPH}/me/todo/lists");
    let mut lists = Vec::new();
    let mut seen_links = HashSet::new();
    loop {
        let page: ListPage = check(client.get(&url).bearer_auth(token).send()?)?.json()?;
        lists.extend(page.value);
        match page.next {
            Some(n) if seen_links.insert(n.clone()) => url = only_graph(&n)?.to_string(),
            _ => break,
        }
    }
    let mut seen = HashSet::new();
    lists.retain(|l| seen.insert(l.id.clone()));
    Ok(lists)
}

// The default list when no name is given, else the one list whose name contains the needle.
fn resolve_list(client: &Client, token: &str, name: Option<&str>) -> Result<String> {
    let lists = all_lists(client, token)?;
    match name {
        None => lists
            .iter()
            .find(|l| l.wellknown.as_deref() == Some("defaultList"))
            .map(|l| l.id.clone())
            .ok_or_else(|| anyhow::anyhow!("no default task list; pass --list")),
        Some(q) => {
            if q.trim().is_empty() {
                bail!("no task list name given");
            }
            if let Some(l) = lists.iter().find(|l| l.id == q) {
                return Ok(l.id.clone());
            }
            let needle = q.to_lowercase();
            let lower = |l: &TodoList| l.display_name.as_deref().unwrap_or("").to_lowercase();
            let hits: Vec<&TodoList> = lists.iter().filter(|l| lower(l).contains(&needle)).collect();
            let exact: Vec<&TodoList> = hits.iter().copied().filter(|l| lower(l) == needle).collect();
            match (hits.len(), exact.as_slice()) {
                (0, _) => bail!("no task list matches {q:?}"),
                (1, _) => Ok(hits[0].id.clone()),
                (_, [one]) => Ok(one.id.clone()),
                _ => bail!("{q:?} matches more than one task list; use a longer name or the id"),
            }
        }
    }
}

pub fn lists(client: &Client) -> Result<()> {
    let token = graph_token(client)?;
    for l in all_lists(client, &token)? {
        println!(
            "{:30.30}  {:12}  {}",
            one_line(l.display_name.as_deref().unwrap_or("")),
            l.wellknown.as_deref().unwrap_or("-"),
            l.id
        );
    }
    Ok(())
}

pub fn list(client: &Client, name: Option<&str>) -> Result<()> {
    let token = graph_token(client)?;
    let tz = local_tz();
    let list_id = resolve_list(client, &token, name)?;
    let mut url = format!("{GRAPH}/me/todo/lists/{}/tasks?$top=50", encode(&list_id));
    let mut seen = HashSet::new();
    let mut seen_links = HashSet::new();
    loop {
        let page: TaskPage = check(
            client
                .get(&url)
                .bearer_auth(&token)
                .header("Prefer", format!("outlook.timezone=\"{tz}\""))
                .send()?,
        )?
        .json()?;
        for t in page.value {
            if !seen.insert(t.id.clone()) {
                continue;
            }
            let mark = if t.status.as_deref() == Some("completed") { "x" } else { " " };
            let due = t
                .due
                .and_then(|d| d.date_time)
                .map(|d| d.chars().take(10).collect::<String>())
                .unwrap_or_default();
            println!(
                "[{mark}]  {:40.40}  {:10}  {}",
                one_line(t.title.as_deref().unwrap_or("")),
                one_line(&due),
                t.id
            );
        }
        match page.next {
            Some(n) if seen_links.insert(n.clone()) => url = only_graph(&n)?.to_string(),
            _ => return Ok(()),
        }
    }
}

pub fn add(client: &Client, title: &str, name: Option<&str>, due: Option<&str>) -> Result<()> {
    let token = graph_token(client)?;
    let list_id = resolve_list(client, &token, name)?;
    let mut task = serde_json::json!({ "title": title });
    if let Some(d) = due {
        task["dueDateTime"] = serde_json::json!({ "dateTime": d, "timeZone": local_tz() });
    }
    let created: Task = check(
        client
            .post(format!("{GRAPH}/me/todo/lists/{}/tasks", encode(&list_id)))
            .bearer_auth(&token)
            .json(&task)
            .send()?,
    )?
    .json()?;
    println!("Added. {}", created.id);
    Ok(())
}

pub fn delete(client: &Client, id: &str, name: Option<&str>) -> Result<()> {
    let token = graph_token(client)?;
    let list_id = resolve_list(client, &token, name)?;
    check(
        client
            .delete(format!("{GRAPH}/me/todo/lists/{}/tasks/{}", encode(&list_id), path_id(id)?))
            .bearer_auth(&token)
            .send()?,
    )?;
    println!("Deleted.");
    Ok(())
}

pub fn done(client: &Client, id: &str, name: Option<&str>) -> Result<()> {
    let token = graph_token(client)?;
    let list_id = resolve_list(client, &token, name)?;
    check(
        client
            .patch(format!("{GRAPH}/me/todo/lists/{}/tasks/{}", encode(&list_id), path_id(id)?))
            .bearer_auth(&token)
            .json(&serde_json::json!({ "status": "completed" }))
            .send()?,
    )?;
    println!("Completed.");
    Ok(())
}
