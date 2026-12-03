use anyhow::Result;
use reqwest::blocking::Client;
use serde::Deserialize;
use std::collections::HashSet;

use crate::graph::{check, graph_token, one_line, only_graph, path_id, GRAPH};

#[derive(Deserialize)]
struct ContactPage {
    value: Vec<Contact>,
    #[serde(rename = "@odata.nextLink")]
    next: Option<String>,
}

#[derive(Deserialize)]
struct Contact {
    id: String,
    #[serde(rename = "displayName")]
    display_name: Option<String>,
    #[serde(rename = "emailAddresses", default)]
    emails: Vec<Email>,
    #[serde(rename = "mobilePhone")]
    mobile: Option<String>,
    #[serde(rename = "businessPhones", default)]
    business_phones: Vec<String>,
}

#[derive(Deserialize)]
struct Email {
    address: Option<String>,
}

pub fn list(client: &Client, count: u32) -> Result<()> {
    let token = graph_token(client)?;
    let mut url =
        format!("{GRAPH}/me/contacts?$select=displayName,emailAddresses,mobilePhone,businessPhones&$top=50&$orderby=displayName");
    let mut seen = HashSet::new();
    let mut seen_links = HashSet::new();
    let mut shown = 0u32;
    loop {
        let page: ContactPage = check(client.get(&url).bearer_auth(&token).send()?)?.json()?;
        for c in page.value {
            if !seen.insert(c.id.clone()) {
                continue;
            }
            let email = c
                .emails
                .iter()
                .find_map(|e| e.address.as_deref().filter(|a| !a.is_empty()))
                .unwrap_or("");
            let phone = c
                .mobile
                .as_deref()
                .filter(|s| !s.is_empty())
                .or_else(|| c.business_phones.iter().find(|p| !p.is_empty()).map(String::as_str))
                .unwrap_or("");
            println!(
                "{:28.28}  {:32.32}  {:16.16}  {}",
                one_line(c.display_name.as_deref().unwrap_or("")),
                one_line(email),
                one_line(phone),
                c.id
            );
            shown += 1;
            if shown >= count {
                return Ok(());
            }
        }
        match page.next {
            Some(n) if seen_links.insert(n.clone()) => url = only_graph(&n)?.to_string(),
            _ => return Ok(()),
        }
    }
}

pub fn add(
    client: &Client,
    name: Option<&str>,
    given: Option<&str>,
    surname: Option<&str>,
    emails: &[String],
    phones: &[String],
) -> Result<()> {
    if name.is_none()
        && given.is_none()
        && surname.is_none()
        && emails.is_empty()
        && phones.is_empty()
    {
        anyhow::bail!("give at least one of --name, --given, --surname, --email or --phone");
    }
    let token = graph_token(client)?;
    let mut contact = serde_json::json!({});
    if let Some(n) = name {
        contact["displayName"] = serde_json::json!(n);
    }
    if let Some(g) = given {
        contact["givenName"] = serde_json::json!(g);
    }
    if let Some(s) = surname {
        contact["surname"] = serde_json::json!(s);
    }
    if !emails.is_empty() {
        contact["emailAddresses"] =
            emails.iter().map(|e| serde_json::json!({ "address": e })).collect();
    }
    if !phones.is_empty() {
        contact["businessPhones"] = serde_json::json!(phones);
    }
    let created: Contact = check(
        client
            .post(format!("{GRAPH}/me/contacts"))
            .bearer_auth(&token)
            .json(&contact)
            .send()?,
    )?
    .json()?;
    println!("Added. {}", created.id);
    Ok(())
}

pub fn delete(client: &Client, id: &str) -> Result<()> {
    let token = graph_token(client)?;
    check(
        client
            .delete(format!("{GRAPH}/me/contacts/{}", path_id(id)?))
            .bearer_auth(&token)
            .send()?,
    )?;
    println!("Deleted.");
    Ok(())
}
