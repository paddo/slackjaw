use anyhow::{Context, Result, anyhow, bail};
use reqwest::blocking::Client;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

const API: &str = "https://slack.com/api";
// An app can put any address in a file's url_private, so the token goes only to this host.
const FILES: &str = "https://files.slack.com/";
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(600);
const MANIFEST: &str = include_str!("../manifest.json");

type Tokens = BTreeMap<String, String>;

fn tokens_path() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").ok_or_else(|| anyhow!("HOME is not set"))?;
    Ok(PathBuf::from(home).join(".config/slackjaw/tokens.json"))
}

pub fn tokens() -> Result<Tokens> {
    let path = tokens_path()?;
    match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).with_context(|| format!("parsing {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Tokens::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

// Renamed over the target, so a crash cannot lose the tokens of the other workspaces.
fn save(tokens: &Tokens) -> Result<()> {
    let path = tokens_path()?;
    fs::DirBuilder::new().recursive(true).mode(0o700).create(path.parent().expect("path has a parent"))?;
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
    file.write_all(&serde_json::to_vec_pretty(tokens)?)?;
    file.sync_all()?;
    fs::rename(&tmp, &path).with_context(|| format!("writing {}", path.display()))
}

pub fn login() -> Result<()> {
    let manifest: Value = serde_json::from_str(MANIFEST)?;
    let url = reqwest::Url::parse_with_params(
        "https://api.slack.com/apps",
        &[("new_app", "1"), ("manifest_json", &manifest.to_string())],
    )?;
    println!(
        "Your browser is opening Slack's Create App page.

  1. Pick the workspace to add and create the app. Slack installs it for you.
  2. When Slack says \"slackjaw is ready!\", click \"Your app credentials\" to expand it.
  3. Copy the User token (xoxp-...), not the App token. Ignore the steps below it.
  4. Paste it here and press Enter.

Closed that window, or already created the app? Open the app from https://api.slack.com/apps,
click Install App in the left sidebar and copy the User OAuth Token.
"
    );
    let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    if !std::process::Command::new(opener).arg(url.as_str()).status().is_ok_and(|s| s.success()) {
        println!("The browser did not open. Open this address yourself:\n{url}\n");
    }
    let token = rpassword::prompt_password("User OAuth Token (hidden): ")?.trim().to_string();
    if !token.starts_with("xoxp-") {
        bail!("that is not a user token; it must start with xoxp-");
    }
    let who = Slack::new(token.clone())?.call("auth.test", &[])?;
    let name = who["url"]
        .as_str()
        .and_then(|url| url.strip_prefix("https://"))
        .and_then(|host| host.split('.').next())
        .ok_or_else(|| anyhow!("Slack returned no workspace address"))?
        .to_string();
    let mut all = tokens()?;
    all.insert(name.clone(), token);
    save(&all)?;
    println!("Added {name} as {}", who["user"].as_str().unwrap_or("?"));
    Ok(())
}

pub struct Slack {
    http: Client,
    token: String,
}

impl Slack {
    fn new(token: String) -> Result<Self> {
        let http = Client::builder().timeout(Duration::from_secs(30)).redirect(reqwest::redirect::Policy::none()).build()?;
        Ok(Self { http, token })
    }

    pub fn connect(workspace: Option<&str>) -> Result<Self> {
        let all = tokens()?;
        let names = || all.keys().cloned().collect::<Vec<_>>().join(", ");
        let token = match workspace {
            _ if all.is_empty() => bail!("no workspaces; run `slackjaw login`"),
            Some(name) => all.get(name).ok_or_else(|| anyhow!("no workspace {name}; you have: {}", names()))?,
            None if all.len() == 1 => all.values().next().expect("one workspace"),
            None => bail!("choose a workspace with -w: {}", names()),
        };
        Self::new(token.clone())
    }

    pub fn call(&self, method: &str, params: &[(&str, &str)]) -> Result<Value> {
        let response = loop {
            let request = self.http.post(format!("{API}/{method}")).bearer_auth(&self.token).form(params);
            let response = request.send().with_context(|| format!("calling {method}"))?;
            if response.status() != 429 {
                break response;
            }
            let header = response.headers().get("retry-after").and_then(|v| v.to_str().ok());
            let wait = header.and_then(|v| v.parse().ok()).unwrap_or(60).max(1);
            if wait > 60 {
                bail!("{method}: rate limited; try again in {wait} seconds");
            }
            // Slack did not process the request, so a repeat cannot send a message twice.
            eprintln!("Slack asked for a pause of {wait} seconds.");
            std::thread::sleep(Duration::from_secs(wait));
        };
        let body: Value = response
            .error_for_status()
            .and_then(|r| r.json())
            .with_context(|| format!("reading the {method} response"))?;
        if body["ok"] != true {
            let needed = body["needed"].as_str().map(|s| format!(" (needs {s})")).unwrap_or_default();
            bail!("{method}: {}{needed}", body["error"].as_str().unwrap_or("unknown error"));
        }
        Ok(body)
    }

    pub fn upload(&self, name: &str, bytes: Vec<u8>) -> Result<String> {
        let ticket = self.call("files.getUploadURLExternal", &[("filename", name), ("length", &bytes.len().to_string())])?;
        let field = |key: &str| ticket[key].as_str().ok_or_else(|| anyhow!("Slack returned no {key} for {name}"));
        let response = self
            .http
            .post(field("upload_url")?)
            .header("Content-Type", "application/octet-stream")
            .timeout(TRANSFER_TIMEOUT)
            .body(bytes)
            .send()
            .with_context(|| format!("uploading {name}"))?;
        if !response.status().is_success() {
            bail!("uploading {name}: HTTP {}", response.status());
        }
        Ok(field("file_id")?.to_string())
    }

    pub fn download(&self, url: &str, path: &Path) -> Result<()> {
        if !url.starts_with(FILES) {
            bail!("the file is not stored in Slack");
        }
        let mut response = self.http.get(url).bearer_auth(&self.token).timeout(TRANSFER_TIMEOUT).send()?;
        // Slack redirects to its sign-in page when the token cannot read the file.
        if !response.status().is_success() {
            bail!("HTTP {}", response.status());
        }
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .with_context(|| format!("creating {}", path.display()))?;
        response.copy_to(&mut file).inspect_err(|_| {
            let _ = fs::remove_file(path);
        }).context("saving the file")?;
        Ok(())
    }

    pub fn pages(&self, method: &str, params: &[(&str, &str)], key: &str, max: usize) -> Result<Vec<Value>> {
        let mut items = Vec::new();
        let mut cursor = String::new();
        loop {
            let limit = (max - items.len()).min(999).to_string();
            let mut params = params.to_vec();
            params.push(("limit", &limit));
            if !cursor.is_empty() {
                params.push(("cursor", &cursor));
            }
            let mut page = self.call(method, &params)?;
            if let Value::Array(found) = page[key].take() {
                items.extend(found);
            }
            cursor = page["response_metadata"]["next_cursor"].as_str().unwrap_or("").to_string();
            if cursor.is_empty() || items.len() >= max {
                items.truncate(max);
                return Ok(items);
            }
        }
    }
}
