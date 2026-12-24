use anyhow::{anyhow, bail, Context, Result};
use pulldown_cmark::{html, CowStr, Event, Options, Parser};
use reqwest::{
    blocking::{Client, RequestBuilder, Response},
    header::RETRY_AFTER,
    StatusCode, Url,
};
use serde::{de::DeserializeOwned, Deserialize};
use std::{
    collections::HashSet,
    fs,
    io::Write,
    ops::ControlFlow,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

const TEAMS_CLIENT: &str = "1fec8e78-bce4-4aaf-ab1b-5451cc387264";
const OFFICE_CLIENT: &str = "d3590ed6-52b3-4102-aeff-aad2292ab01c";
const AUTHORITY: &str = "https://login.microsoftonline.com/organizations/oauth2/v2.0";
const NATIVE_SCOPE: &str = "offline_access openid profile https://api.spaces.skype.com/.default";
const GRAPH_SCOPE: &str = "https://graph.microsoft.com/Chat.ReadWrite https://graph.microsoft.com/Mail.ReadWrite https://graph.microsoft.com/Mail.Send https://graph.microsoft.com/Files.ReadWrite.All https://graph.microsoft.com/Calendars.ReadWrite https://graph.microsoft.com/Contacts.ReadWrite https://graph.microsoft.com/Tasks.ReadWrite offline_access";

pub const GRAPH: &str = "https://graph.microsoft.com/v1.0";
const GRAPH_HOST: &str = "graph.microsoft.com";
const MAX_RETRIES: u32 = 3;
const MAX_RETRY_WAIT: Duration = Duration::from_secs(60);

#[derive(Deserialize)]
struct DeviceCode {
    device_code: String,
    interval: u64,
    expires_in: u64,
    message: String,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
    refresh_token: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

pub(crate) fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("HOME is not set"))
}

pub(crate) fn config_dir() -> Result<PathBuf> {
    Ok(home()?.join(".config/natter"))
}

fn token_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("refresh_token"))
}

fn read_token() -> Result<String> {
    let path = token_path()?;
    match fs::read_to_string(&path) {
        Ok(s) if s.trim().is_empty() => bail!("not signed in; run `natter login`"),
        Ok(s) => Ok(s.trim().to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            bail!("not signed in; run `natter login`")
        }
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

// The refresh token is the long-lived credential, so the file is 0600 under a 0700 directory. It is
// written to a temp file and renamed over the target, so a crash cannot leave the only copy empty.
fn write_token(token: &str) -> Result<()> {
    let path = token_path()?;
    let dir = path.parent().expect("token path has a parent");
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("securing {}", dir.display()))?;
    let tmp = dir.join(format!("refresh_token.{}.tmp", std::process::id()));
    let result = (|| -> std::io::Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(token.as_bytes())?;
        f.sync_all()?;
        fs::rename(&tmp, &path)?;
        Ok(())
    })()
    .with_context(|| format!("writing {}", path.display()));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

pub fn snippet(s: &str) -> String {
    let s = s.trim();
    match s.char_indices().nth(400) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

// A Graph message or attachment id can hold /, + and =, so it must be percent-encoded as one path
// segment before it goes into a URL.
pub fn encode(s: &str) -> String {
    urlencoding::encode(s).into_owned()
}

// A user-supplied id goes into a URL path, so reject the segments a path resolves away (empty, "."
// or "..") before encoding; otherwise `events/..` would normalise to the whole collection.
pub(crate) fn path_id(s: &str) -> Result<String> {
    if s.trim().is_empty() || s == "." || s == ".." {
        bail!("invalid id {s:?}");
    }
    Ok(encode(s))
}

pub(crate) fn unsafe_char(c: char) -> bool {
    c.is_control()
        || c == '\u{2028}'
        || c == '\u{2029}'
        || c == '\u{061c}'
        || ('\u{200b}'..='\u{200f}').contains(&c)
        || ('\u{202a}'..='\u{202e}').contains(&c)
        || ('\u{2066}'..='\u{2069}').contains(&c)
        || c == '\u{feff}'
}

// Other people control subjects, names, topics and bodies, so strip control and bidi characters
// before printing: a value could otherwise inject terminal escapes or forge a line of output.
pub fn one_line(s: &str) -> String {
    s.chars().filter(|c| !unsafe_char(*c)).collect()
}

// As one_line, but keep the newlines and tabs that a message body needs.
pub fn clean(s: &str) -> String {
    s.chars()
        .filter(|c| *c == '\n' || *c == '\t' || !unsafe_char(*c))
        .collect()
}

pub fn only_graph(url: &str) -> Result<&str> {
    if url.starts_with("https://graph.microsoft.com/") {
        Ok(url)
    } else {
        bail!("refusing a pagination link that is not on graph.microsoft.com")
    }
}

#[derive(Deserialize)]
struct Page<T> {
    value: Vec<T>,
    #[serde(rename = "@odata.nextLink")]
    next: Option<String>,
}

// Hands each page of a Graph collection to `each` until it breaks or the links run out. A repeated
// link also ends the walk, so a paging cycle cannot loop forever.
pub(crate) fn pages<T: DeserializeOwned>(
    client: &Client,
    token: &str,
    mut url: String,
    prefer: Option<&str>,
    mut each: impl FnMut(Vec<T>) -> ControlFlow<()>,
) -> Result<()> {
    let mut seen_links = HashSet::new();
    loop {
        let mut req = client.get(&url).bearer_auth(token);
        if let Some(p) = prefer {
            req = req.header("Prefer", p);
        }
        let page: Page<T> = check(req.send_graph()?)?.json()?;
        if each(page.value).is_break() {
            return Ok(());
        }
        match page.next {
            Some(n) if seen_links.insert(n.clone()) => url = only_graph(&n)?.to_string(),
            _ => return Ok(()),
        }
    }
}

pub(crate) fn prefer_tz() -> String {
    format!("outlook.timezone=\"{}\"", local_tz())
}

// The machine's IANA time zone from the /etc/localtime symlink, which Graph accepts; UTC if unknown.
// The FOCI token has no MailboxSettings scope, so the mailbox zone is out of reach.
pub(crate) fn local_tz() -> String {
    if let Some(tz) = std::env::var("TZ").ok().filter(|t| !t.is_empty() && t != ":") {
        return tz.trim_start_matches(':').to_string();
    }
    fs::read_link("/etc/localtime")
        .ok()
        .and_then(|p| tz_from_link(&p.to_string_lossy()))
        .unwrap_or_else(|| "UTC".to_string())
}

pub(crate) fn tz_from_link(target: &str) -> Option<String> {
    let zone = target.rsplit_once("zoneinfo/").map(|(_, z)| z)?;
    let zone = zone
        .strip_prefix("posix/")
        .or_else(|| zone.strip_prefix("right/"))
        .unwrap_or(zone);
    (!zone.is_empty()).then(|| zone.to_string())
}

// Render a message body from Markdown so code fences keep their whitespace and formatting shows.
// A soft line break becomes a hard one, because a line break typed into a message is meant literally.
pub fn to_html(md: &str) -> String {
    let parser = Parser::new_ext(md, Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES)
        .flat_map(|e| match e {
            Event::SoftBreak => vec![Event::HardBreak],
            // Inline HTML as text escapes it, so a literal <name> or Vec<T> survives as typed.
            Event::InlineHtml(t) => vec![Event::Text(t)],
            // The parser emits a block-HTML run one Event::Html per line; keep the line as escaped
            // text and the break that ends it, so the tags and the line breaks both survive.
            Event::Html(t) => {
                let mut out = vec![Event::Text(CowStr::from(t.trim_end_matches('\n').to_string()))];
                if t.ends_with('\n') {
                    out.push(Event::HardBreak);
                }
                out
            }
            other => vec![other],
        });
    let mut out = String::new();
    html::push_html(&mut out, parser);
    out
}

// A reply comment is placed into an HTML body, so a plain comment is escaped and its newlines turned
// into <br> rather than sent as text the client would read as markup.
pub fn plain_to_html(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('\n', "<br>")
}

// Entra answers pending polls and refresh failures with an error JSON, so the body is parsed on any
// status; a non-JSON body (a gateway 5xx, say) is reported with its status instead of an opaque
// decode error.
fn token_post(client: &Client, params: &[(&str, &str)]) -> Result<TokenResponse> {
    let resp = client.post(format!("{AUTHORITY}/token")).form(params).send()?;
    let status = resp.status();
    let body = resp.text()?;
    serde_json::from_str(&body)
        .map_err(|_| anyhow!("token endpoint returned {status} with an unexpected body"))
}

pub(crate) trait SendGraph {
    fn send_graph(self) -> reqwest::Result<Response>;
}

impl SendGraph for RequestBuilder {
    // Graph does not process a request it answers with 429, so repeating one is safe even for a
    // POST that sends a message. MUST NOT retry any other failure: its outcome is unknown.
    fn send_graph(self) -> reqwest::Result<Response> {
        let mut req = self;
        for retry in 0..MAX_RETRIES {
            let Some(next) = req.try_clone() else { break };
            let resp = req.send()?;
            if resp.status() != StatusCode::TOO_MANY_REQUESTS {
                return Ok(resp);
            }
            let asked = resp.headers().get(RETRY_AFTER).map(|v| v.to_str().unwrap_or_default());
            let Some(wait) = retry_wait(asked, retry) else {
                return Ok(resp);
            };
            eprintln!("Graph is rate limiting; retrying in {}s", wait.as_secs());
            thread::sleep(wait);
            req = next;
        }
        req.send()
    }
}

// None means do not retry: the wait is too long, or is not the whole seconds that Graph documents.
fn retry_wait(asked: Option<&str>, retry: u32) -> Option<Duration> {
    let seconds = match asked {
        Some(s) => s.trim().parse().ok()?,
        None => 2 << retry,
    };
    Some(Duration::from_secs(seconds)).filter(|w| *w <= MAX_RETRY_WAIT)
}

pub fn check(resp: Response) -> Result<Response> {
    if resp.status().is_success() {
        return Ok(resp);
    }
    Err(failure(resp))
}

pub(crate) fn failure(resp: Response) -> anyhow::Error {
    let status = resp.status();
    let call = graph_path(resp.url()).map(|p| format!(" for {p}")).unwrap_or_default();
    let body = resp.text().unwrap_or_default();
    anyhow!("Graph returned {status}{call}: {}", one_line(&snippet(&body)))
}

// A redirect or upload-session address authorises on its own, and a /shares path encodes a file's
// sharing link, so neither is safe to print.
fn graph_path(url: &Url) -> Option<&str> {
    let safe = url.host_str() == Some(GRAPH_HOST) && !url.path().contains("/shares/");
    safe.then(|| url.path())
}

// Device-code against the Teams client asks only for a Teams-native scope, which the tenant has
// already consented, so no admin approval is prompted. The refresh token it returns is a FOCI
// family token; graph_token() redeems it for a Graph audience.
pub fn login(client: &Client) -> Result<()> {
    let dc: DeviceCode = check(
        client
            .post(format!("{AUTHORITY}/devicecode"))
            .form(&[("client_id", TEAMS_CLIENT), ("scope", NATIVE_SCOPE)])
            .send()?,
    )?
    .json()?;
    println!("{}", dc.message);

    let params = [
        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
        ("client_id", TEAMS_CLIENT),
        ("device_code", dc.device_code.as_str()),
    ];
    let deadline = Instant::now() + Duration::from_secs(dc.expires_in);
    let mut interval = dc.interval;
    loop {
        thread::sleep(Duration::from_secs(interval));
        if Instant::now() >= deadline {
            bail!("the device code expired; run `natter login` again");
        }
        // Any error here (a transport blip or a gateway 5xx with a non-JSON body) is transient; the
        // deadline bounds the retries.
        let Ok(tr) = token_post(client, &params) else {
            continue;
        };
        if let Some(rt) = tr.refresh_token {
            write_token(&rt)?;
            println!("Signed in.");
            return Ok(());
        }
        match tr.error.as_deref() {
            Some("authorization_pending") => continue,
            Some("slow_down") => {
                interval += 5;
                continue;
            }
            Some(e) => bail!("{e}: {}", tr.error_description.unwrap_or_default()),
            None => bail!("no token and no error in the response"),
        }
    }
}

// Redeem the stored FOCI refresh token against the Office client for a Graph token. Each redeem
// returns a fresh refresh token; store it so the sign-in keeps working.
pub fn graph_token(client: &Client) -> Result<String> {
    let rt = read_token()?;
    let tr = token_post(
        client,
        &[
            ("grant_type", "refresh_token"),
            ("client_id", OFFICE_CLIENT),
            ("refresh_token", rt.as_str()),
            ("scope", GRAPH_SCOPE),
        ],
    )?;
    if let Some(e) = tr.error {
        let desc = one_line(&snippet(&tr.error_description.unwrap_or_default()));
        if e == "invalid_grant" {
            bail!("session invalid; run `natter login` if it expired, or a requested scope is not consented in your tenant: {desc}");
        }
        bail!("token redeem failed ({e}): {desc}");
    }
    let access = tr
        .access_token
        .ok_or_else(|| anyhow!("no access token in the response"))?;
    if let Some(new_rt) = tr.refresh_token {
        write_token(&new_rt)
            .context("the refresh token rotated but could not be saved; re-run `natter login`")?;
    }
    Ok(access)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Read,
        net::TcpListener,
    };

    // Answers one connection per status, then reports how many requests arrived.
    fn serve(statuses: &'static [&'static str]) -> (String, thread::JoinHandle<usize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            for status in statuses {
                let (mut s, _) = listener.accept().unwrap();
                let _ = s.read(&mut [0; 4096]).unwrap();
                write!(s, "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            }
            statuses.len()
        });
        (url, server)
    }

    #[test]
    fn a_429_is_sent_again() {
        let (url, server) = serve(&["429 Too Many Requests\r\nRetry-After: 0", "201 Created"]);
        let resp = Client::new().post(url).body("hi").send_graph().unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        assert_eq!(server.join().unwrap(), 2);
    }

    #[test]
    fn retries_run_out() {
        let (url, server) = serve(&["429 Too Many Requests\r\nRetry-After: 0"; 4]);
        let resp = Client::new().post(url).body("hi").send_graph().unwrap();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(server.join().unwrap(), 4);
    }

    // The server takes one connection, so a second send would fail instead of returning the status.
    #[test]
    fn a_server_error_or_a_long_wait_is_not_retried() {
        for status in ["503 Service Unavailable", "429 Too Many Requests\r\nRetry-After: 3600"] {
            let (url, server) = serve(Box::leak(Box::new([status])));
            let resp = Client::new().post(url).body("hi").send_graph().unwrap();
            assert!(status.starts_with(resp.status().as_str()));
            assert_eq!(server.join().unwrap(), 1);
        }
    }

    #[test]
    fn retry_wait_follows_graph_then_backs_off() {
        assert_eq!(retry_wait(Some("22"), 0), Some(Duration::from_secs(22)));
        assert_eq!(retry_wait(None, 0), Some(Duration::from_secs(2)));
        assert_eq!(retry_wait(None, 2), Some(Duration::from_secs(8)));
        assert_eq!(retry_wait(Some("61"), 0), None);
        assert_eq!(retry_wait(Some("Tue, 22 Dec 2026 13:21:12 GMT"), 0), None);
    }

    #[test]
    fn only_a_graph_path_is_printed() {
        let graph = Url::parse("https://graph.microsoft.com/v1.0/me?$select=id").unwrap();
        assert_eq!(graph_path(&graph), Some("/v1.0/me"));
        let signed = Url::parse("https://contoso.sharepoint.com/secret?tempauth=x").unwrap();
        assert_eq!(graph_path(&signed), None);
        let share = Url::parse("https://graph.microsoft.com/v1.0/shares/u!aHR0cHM/driveItem/content").unwrap();
        assert_eq!(graph_path(&share), None);
    }

    #[test]
    fn inline_tag_survives_escaped() {
        let html = to_html("use Vec<String> here");
        assert!(html.contains("Vec&lt;String&gt;"), "{html}");
        assert!(!html.contains("<String>"), "{html}");
    }

    #[test]
    fn block_html_lines_keep_their_breaks() {
        let html = to_html("<div>\nfoo\nbar");
        assert!(html.contains("&lt;div&gt;"), "{html}");
        assert!(!html.contains("foobar"), "{html}");
        assert!(html.contains("<br"), "{html}");
    }

    #[test]
    fn code_fence_keeps_whitespace() {
        let html = to_html("```\n    indented line\n```");
        assert!(html.contains("<pre>"), "{html}");
        assert!(html.contains("    indented line"), "{html}");
    }

    #[test]
    fn emphasis_renders() {
        assert!(to_html("**bold**").contains("<strong>bold</strong>"));
    }

    #[test]
    fn soft_break_becomes_hard_break() {
        assert!(to_html("line one\nline two").contains("<br"));
    }

    #[test]
    fn plain_to_html_escapes_and_breaks() {
        assert_eq!(plain_to_html("a & <b>\nc"), "a &amp; &lt;b><br>c");
    }

    #[test]
    fn tz_from_link_reads_iana_name() {
        assert_eq!(
            tz_from_link("/var/db/timezone/zoneinfo/Australia/Sydney").as_deref(),
            Some("Australia/Sydney")
        );
        assert_eq!(
            tz_from_link("/usr/share/zoneinfo/posix/Europe/Paris").as_deref(),
            Some("Europe/Paris")
        );
        assert_eq!(
            tz_from_link("/mnt/zoneinfo/usr/share/zoneinfo/Asia/Tokyo").as_deref(),
            Some("Asia/Tokyo")
        );
        assert_eq!(tz_from_link("/x/zoneinfo/"), None);
        assert_eq!(tz_from_link("/etc/localtime"), None);
    }

    #[test]
    fn one_line_drops_line_and_paragraph_separators() {
        assert_eq!(one_line("a\u{2028}b\u{2029}c"), "abc");
    }

    #[test]
    fn one_line_drops_bidi_and_zero_width() {
        assert_eq!(one_line("a\u{200e}b\u{200f}c\u{061c}d\u{200b}e\u{feff}f"), "abcdef");
    }

    #[test]
    fn one_line_drops_control_and_newlines() {
        let out = one_line("a\u{1b}[2Jb\nc");
        assert!(!out.contains('\u{1b}'));
        assert!(!out.contains('\n'));
    }

    #[test]
    fn clean_keeps_newlines_drops_escapes() {
        let out = clean("line1\nline2\u{1b}X");
        assert!(out.contains('\n'));
        assert!(!out.contains('\u{1b}'));
    }
}
