use anyhow::{anyhow, bail, Context, Result};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions, Permissions},
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::{
    chat,
    graph::{config_dir, graph_token, home, one_line},
};

const AGENT: &str = "com.github.paddo.natter.scheduled";
// A message this late is likely stale, so it is reported instead of sent.
const MAX_LATE_SECS: i64 = 12 * 60 * 60;

const PENDING: &str = "json";
// A job is renamed to this before it is sent, so a run that dies part-way never sends it twice.
const SENDING: &str = "sending";
const FAILED: &str = "failed";

#[derive(Serialize, Deserialize)]
struct Job {
    at: i64,
    chat: String,
    label: Option<String>,
    message: String,
    attach: Vec<PathBuf>,
    plain: bool,
    error: Option<String>,
}

pub fn add(client: &Client, chat: &str, message: &str, attach: &[PathBuf], plain: bool, at: &str) -> Result<()> {
    if !cfg!(target_os = "macos") {
        bail!("--at needs macOS: it uses launchd to send the message later");
    }
    let at = parse_local(at)?;
    if at <= now() {
        bail!("--at is in the past");
    }
    let attach = attach
        .iter()
        .map(|p| {
            let full = fs::canonicalize(p).with_context(|| format!("reading {}", p.display()))?;
            File::open(&full).with_context(|| format!("reading {}", p.display()))?;
            Ok(full)
        })
        .collect::<Result<Vec<_>>>()?;
    let token = graph_token(client)?;
    let (chat, label) = chat::resolve_chat_labelled(client, &token, chat)?;
    let job = Job { at, chat, label, message: message.to_string(), attach, plain, error: None };
    let dir = jobs_dir()?;
    let _lock = lock(&dir)?;
    let id = new_id(&dir);
    let path = file(&dir, &id, PENDING);
    write_job(&path, &job)?;
    if let Err(e) = install_agent() {
        let _ = fs::remove_file(&path);
        return Err(e);
    }
    println!("Scheduled for {} to {}.  {id}", local(at), one_line(job.target()));
    Ok(())
}

pub fn list() -> Result<()> {
    let dir = jobs_dir()?;
    let _lock = lock(&dir)?;
    let jobs = load(&dir)?;
    if jobs.is_empty() {
        println!("no scheduled messages");
    }
    for (id, state, job) in jobs {
        let state = match state {
            PENDING => "pending",
            // Under the lock no run is sending, so this one died part-way.
            SENDING => "unknown",
            _ => "failed",
        };
        println!("{}  {state:7}  {:30.30}  {:40.40}  {id}", local(job.at), one_line(job.target()), one_line(&job.message));
        if let Some(e) = job.error {
            println!("    {}", one_line(&e));
        }
    }
    Ok(())
}

pub fn remove(id: &str) -> Result<()> {
    let dir = jobs_dir()?;
    let _lock = lock(&dir)?;
    let (id, state, job) = load(&dir)?
        .into_iter()
        .find(|(known, _, _)| known == id)
        .ok_or_else(|| anyhow!("no scheduled message {id}"))?;
    fs::remove_file(file(&dir, &id, state))?;
    println!("Removed the message for {} to {}.", local(job.at), one_line(job.target()));
    remove_agent_if_idle(&dir)
}

// launchd runs this every minute. It holds the lock throughout, so nothing can stop the agent mid-send.
pub fn run(client: &Client) -> Result<()> {
    let dir = jobs_dir()?;
    let _lock = lock(&dir)?;
    for (id, state, job) in load(&dir)? {
        if state != PENDING || job.at > now() {
            continue;
        }
        // Nothing is sent yet, so a failure here, such as no network after a wake, is tried again next minute.
        let ready = graph_token(client);
        let late = now() - job.at > MAX_LATE_SECS;
        match ready {
            Err(e) if !late => {
                eprintln!("{id}: {e}");
                continue;
            }
            Err(e) => {
                fs::rename(file(&dir, &id, PENDING), file(&dir, &id, SENDING))?;
                fail(&dir, &id, job, format!("not sent: {e}"))?;
                continue;
            }
            Ok(_) => fs::rename(file(&dir, &id, PENDING), file(&dir, &id, SENDING))?,
        }
        if late {
            fail(&dir, &id, job, "not sent: this Mac was off or asleep for more than 12 hours after the time".into())?;
            continue;
        }
        match chat::send(client, &job.chat, &job.message, &job.attach, job.plain) {
            Ok(()) => fs::remove_file(file(&dir, &id, SENDING))?,
            Err(e) => fail(&dir, &id, job, format!("{e}; read the chat before you send it again"))?,
        }
    }
    remove_agent_if_idle(&dir)
}

impl Job {
    fn target(&self) -> &str {
        self.label.as_deref().unwrap_or(&self.chat)
    }
}

fn fail(dir: &Path, id: &str, mut job: Job, error: String) -> Result<()> {
    notify(&format!("To {}: {}", one_line(job.target()), one_line(&error)));
    job.error = Some(error);
    write_job(&file(dir, id, FAILED), &job)?;
    fs::remove_file(file(dir, id, SENDING))?;
    Ok(())
}

fn notify(text: &str) {
    let _ = Command::new("/usr/bin/osascript")
        .args(["-e", "on run argv", "-e", "display notification (item 1 of argv) with title \"natter: scheduled message failed\"", "-e", "end run", text])
        .status();
}

fn jobs_dir() -> Result<PathBuf> {
    let dir = config_dir()?.join("scheduled");
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    fs::set_permissions(&dir, Permissions::from_mode(0o700)).with_context(|| format!("securing {}", dir.display()))?;
    Ok(dir)
}

fn lock(dir: &Path) -> Result<File> {
    let f = OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(dir.join("lock"))?;
    f.lock()?;
    Ok(f)
}

fn file(dir: &Path, id: &str, state: &str) -> PathBuf {
    dir.join(format!("{id}.{state}"))
}

fn new_id(dir: &Path) -> String {
    let mut n = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis());
    while [PENDING, SENDING, FAILED].iter().any(|s| file(dir, &n.to_string(), s).exists()) {
        n += 1;
    }
    n.to_string()
}

fn write_job(path: &Path, job: &Job) -> Result<()> {
    let tmp = path.with_extension("tmp");
    let mut f = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
    f.write_all(&serde_json::to_vec(job)?)?;
    f.sync_all()?;
    fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))
}

fn load(dir: &Path) -> Result<Vec<(String, &'static str, Job)>> {
    let mut jobs = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or_default();
        let Some(state) = [PENDING, SENDING, FAILED].into_iter().find(|s| *s == ext) else {
            continue;
        };
        let id = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default().to_string();
        let job: Job = serde_json::from_slice(&fs::read(&path)?).with_context(|| format!("reading {}", path.display()))?;
        jobs.push((id, state, job));
    }
    jobs.sort_by(|a, b| (a.2.at, &a.0).cmp(&(b.2.at, &b.0)));
    Ok(jobs)
}

fn plist_path() -> Result<PathBuf> {
    Ok(home()?.join("Library/LaunchAgents").join(format!("{AGENT}.plist")))
}

fn plist(exe: &str) -> String {
    let exe = exe.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>{AGENT}</string>
<key>ProgramArguments</key><array><string>{exe}</string><string>run-scheduled</string></array>
<key>StartInterval</key><integer>60</integer>
<key>RunAtLoad</key><true/>
</dict></plist>
"#
    )
}

fn launchctl(args: &[&str]) -> Result<std::process::Output> {
    Command::new("/bin/launchctl").args(args).output().context("running launchctl")
}

fn domain() -> String {
    format!("gui/{}", unsafe { libc::getuid() })
}

fn install_agent() -> Result<()> {
    let exe = std::env::current_exe()?;
    let want = plist(exe.to_str().ok_or_else(|| anyhow!("{} is not UTF-8", exe.display()))?);
    let path = plist_path()?;
    let target = format!("{}/{AGENT}", domain());
    let loaded = launchctl(&["print", &target])?.status.success();
    if loaded && fs::read_to_string(&path).is_ok_and(|have| have == want) {
        return Ok(());
    }
    if loaded {
        launchctl(&["bootout", &target])?;
    }
    fs::create_dir_all(path.parent().expect("plist path has a parent"))?;
    fs::write(&path, want).with_context(|| format!("writing {}", path.display()))?;
    let plist = path.to_str().ok_or_else(|| anyhow!("{} is not UTF-8", path.display()))?;
    // launchd refuses a bootstrap for a moment after a bootout of the same label.
    for _ in 0..10 {
        if launchctl(&["bootstrap", &domain(), plist])?.status.success() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(500));
    }
    let _ = fs::remove_file(&path);
    bail!("launchd did not accept the scheduled-send agent; the message is not scheduled")
}

// The bootout stops this process when launchd started it, so it MUST come last.
fn remove_agent_if_idle(dir: &Path) -> Result<()> {
    if load(dir)?.iter().any(|(_, state, _)| *state == PENDING) {
        return Ok(());
    }
    let path = plist_path()?;
    if path.exists() {
        fs::remove_file(&path)?;
        launchctl(&["bootout", &format!("{}/{AGENT}", domain())])?;
    }
    Ok(())
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn local_tm(at: i64) -> libc::tm {
    let mut tm = unsafe { std::mem::zeroed() };
    let t = at as libc::time_t;
    unsafe { libc::localtime_r(&t, &mut tm) };
    tm
}

fn local(at: i64) -> String {
    let tm = local_tm(at);
    format!("{:04}-{:02}-{:02} {:02}:{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min)
}

// A local time such as 2026-12-05T14:00 or 2026-12-05T14:00:00, to seconds since the Unix epoch.
fn parse_local(s: &str) -> Result<i64> {
    let bad = || anyhow!("--at must be a local time such as 2026-12-05T14:00");
    let shape = |c: char| if c.is_ascii_digit() { '0' } else { c };
    let shape: String = s.chars().map(shape).collect();
    if shape != "0000-00-00T00:00" && shape != "0000-00-00T00:00:00" {
        return Err(bad());
    }
    let n = |from: usize| s[from..from + 2].parse::<i32>().map_err(|_| bad());
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = s[..4].parse::<i32>().map_err(|_| bad())? - 1900;
    tm.tm_mon = n(5)? - 1;
    tm.tm_mday = n(8)?;
    tm.tm_hour = n(11)?;
    tm.tm_min = n(14)?;
    tm.tm_sec = if s.len() > 16 { n(17)? } else { 0 };
    tm.tm_isdst = -1;
    let at = unsafe { libc::mktime(&mut tm) } as i64;
    // mktime rolls a date or time that does not exist into one that does.
    if local(at) != s[..16].replacen('T', " ", 1) {
        bail!("{s} does not exist in the local time zone");
    }
    Ok(at)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(at: i64) -> Job {
        Job { at, chat: "19:a@thread.v2".into(), label: Some("Team".into()), message: "hi\nthere".into(), attach: vec![], plain: false, error: None }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("natter-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_local_time_round_trips_with_or_without_seconds() {
        let at = parse_local("2027-01-04T08:00").unwrap();
        assert_eq!(local(at), "2027-01-04 08:00");
        assert_eq!(parse_local("2027-01-04T08:00:30").unwrap(), at + 30);
    }

    #[test]
    fn a_malformed_or_impossible_time_is_refused() {
        for s in ["", "tomorrow", "2027-01-04", "2027-01-04 08:00", "2027-01-04T08:00Z", "2027-02-30T08:00", "2027-13-01T08:00", "2027-01-04T25:00", "２027-01-04T08:00"] {
            assert!(parse_local(s).is_err(), "{s}");
        }
    }

    #[test]
    fn jobs_load_in_time_order_with_their_state_and_skip_other_files() {
        let dir = temp_dir("load");
        write_job(&file(&dir, "2", PENDING), &job(200)).unwrap();
        write_job(&file(&dir, "1", FAILED), &job(300)).unwrap();
        write_job(&file(&dir, "3", SENDING), &job(100)).unwrap();
        fs::write(dir.join("lock"), "").unwrap();
        fs::write(dir.join("4.tmp"), "half").unwrap();
        let got: Vec<_> = load(&dir).unwrap().into_iter().map(|(id, state, _)| (id, state)).collect();
        assert_eq!(got, [("3".into(), SENDING), ("2".into(), PENDING), ("1".to_string(), FAILED)]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_job_file_is_private() {
        let dir = temp_dir("mode");
        let path = file(&dir, "1", PENDING);
        write_job(&path, &job(1)).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_plist_escapes_the_binary_path() {
        assert!(plist("/a & <b>/natter").contains("<string>/a &amp; &lt;b&gt;/natter</string>"));
    }
}
