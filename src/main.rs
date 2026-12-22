mod slack;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use slack::Slack;
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};

#[derive(Parser)]
#[command(version, about = "Slack from the command line, as yourself, across several workspaces")]
struct Cli {
    /// Workspace name, as `workspaces` shows it; optional when there is only one
    #[arg(short, long, global = true)]
    workspace: Option<String>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Add a workspace: create its Slack app in the browser, then paste the token
    Login,
    /// List the workspaces you added
    Workspaces,
    /// List your channels and direct messages with their ids
    Channels,
    /// Show a channel's recent messages, oldest first, with each message's ts
    Read {
        /// a channel or person, by id or case-insensitive substring
        channel: String,
        #[arg(short = 'n', long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..))]
        count: u32,
        /// show the whole thread whose first message has this ts
        #[arg(short, long, conflicts_with = "count")]
        thread: Option<String>,
    },
    /// Search messages in every conversation you can see; Slack filters such as after:2026-12-01 and in:<#C012AB3CD> work
    Search {
        query: String,
        #[arg(short = 'n', long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=20))]
        count: u32,
    },
    /// Send a message as yourself
    Send {
        /// an id, or the full name as `channels` shows it, such as #general or "@Ada Lovelace"
        channel: String,
        message: String,
        /// reply in the thread whose first message has this ts; not the ts of a reply
        #[arg(short, long)]
        thread: Option<String>,
        /// attach a file; repeat for more
        #[arg(long = "attach")]
        attach: Vec<PathBuf>,
    },
    /// Download the files of one message, by the ts that `read` shows
    Download {
        /// a channel or person, by id or case-insensitive substring
        channel: String,
        ts: String,
        #[arg(long, default_value = ".")]
        out: PathBuf,
    },
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or("")
}

// Message text and names come from other people, so terminal escape sequences are removed.
fn clean(s: &str) -> String {
    s.chars().filter(|c| matches!(c, '\n' | '\t') || !c.is_control()).collect()
}

fn time(ts: &str) -> String {
    ts.split('.')
        .next()
        .and_then(|s| s.parse().ok())
        .and_then(|s| chrono::DateTime::from_timestamp(s, 0))
        .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

fn user_name(user: &Value) -> String {
    [text(&user["profile"], "display_name"), text(&user["profile"], "real_name"), text(user, "name")]
        .into_iter()
        .find(|name| !name.is_empty())
        .unwrap_or("?")
        .to_string()
}

struct Users<'a> {
    slack: &'a Slack,
    names: HashMap<String, String>,
}

impl<'a> Users<'a> {
    fn new(slack: &'a Slack) -> Self {
        Self { slack, names: HashMap::new() }
    }

    fn load_all(&mut self) -> Result<()> {
        let users = self.slack.pages("users.list", &[], "members", usize::MAX)?;
        self.names.extend(users.iter().map(|user| (text(user, "id").to_string(), user_name(user))));
        Ok(())
    }

    fn name(&mut self, id: &str) -> String {
        if let Some(name) = self.names.get(id) {
            return name.clone();
        }
        let name = match self.slack.call("users.info", &[("user", id)]) {
            Ok(body) => user_name(&body["user"]),
            Err(_) => id.to_string(),
        };
        self.names.insert(id.to_string(), name.clone());
        name
    }
}

// Slack sends mentions and links as <...> and escapes only &, < and >.
fn render(raw: &str, name: &mut dyn FnMut(&str) -> String) -> String {
    let mut out = String::new();
    let mut rest = raw;
    while let Some((before, tail)) = rest.split_once('<') {
        out.push_str(before);
        let Some((inside, after)) = tail.split_once('>') else {
            out.push('<');
            rest = tail;
            continue;
        };
        let (target, label) = inside.split_once('|').unwrap_or((inside, ""));
        if let Some(id) = target.strip_prefix('@') {
            out.push_str(&format!("@{}", name(id)));
        } else if let Some(id) = target.strip_prefix('#') {
            out.push_str(&format!("#{}", if label.is_empty() { id } else { label }));
        } else if let Some(special) = target.strip_prefix('!') {
            out.push_str(&if label.is_empty() { format!("@{special}") } else { label.to_string() });
        } else if label.is_empty() || target.ends_with(label) {
            out.push_str(target);
        } else {
            out.push_str(&format!("{label} ({target})"));
        }
        rest = after;
    }
    out.push_str(rest);
    clean(&out.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&"))
}

fn print_message(heading: &str, body: &str) {
    println!("{}", clean(heading).replace('\n', " "));
    for line in body.lines() {
        println!("    {line}");
    }
}

fn show(message: &Value, users: &mut Users) {
    let author = match text(message, "user") {
        "" => text(message, "username").to_string(),
        id => users.name(id),
    };
    let ts = text(message, "ts");
    let replies = match message["reply_count"].as_u64() {
        Some(n) if n > 0 => format!("  ({n} replies)"),
        _ => String::new(),
    };
    let mut parts = vec![text(message, "text").to_string()];
    if parts[0].is_empty() {
        parts = message["attachments"].as_array().into_iter().flatten().map(|a| text(a, "fallback").to_string()).collect();
    }
    parts.extend(message["files"].as_array().into_iter().flatten().map(|f| format!("[file: {}]", text(f, "name"))));
    let mut body = parts.join("\n");
    // Slack gives events such as a huddle or a canvas edit a subtype but no text.
    if body.is_empty() {
        body = format!("[{}]", text(message, "subtype"));
    }
    print_message(&format!("{}  {author}{replies}  {ts}", time(ts)), &render(&body, &mut |id| users.name(id)));
}

struct Channel {
    id: String,
    label: String,
}

fn channels(slack: &Slack, users: &mut Users) -> Result<Vec<Channel>> {
    let params = [("types", "public_channel,private_channel,mpim,im"), ("exclude_archived", "true")];
    let found = slack.pages("users.conversations", &params, "channels", usize::MAX)?;
    users.load_all()?;
    let mut all: Vec<Channel> = found
        .iter()
        .map(|c| Channel {
            id: text(c, "id").to_string(),
            label: match text(c, "user") {
                "" => format!("#{}", text(c, "name")),
                user => format!("@{}", clean(&users.name(user)).replace('\n', " ")),
            },
        })
        .collect();
    all.sort_by_key(|c| c.label.to_lowercase());
    Ok(all)
}

fn is_id(s: &str) -> bool {
    s.len() >= 9 && s.starts_with(['C', 'D', 'G']) && s.contains(|c: char| c.is_ascii_digit())
        && s.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
}

#[derive(Clone, Copy, PartialEq)]
enum Match {
    Partial,
    // A send must not guess: "Ada" could be #ada, #canada or a group message that includes Ada.
    FullName,
}

fn find(all: Vec<Channel>, wanted: &str, rule: Match) -> Result<Channel> {
    let name = wanted.to_lowercase();
    let label = |c: &Channel| c.label.to_lowercase();
    let is_exact = |c: &Channel| c.id == wanted || label(c) == name || (rule == Match::Partial && label(c)[1..] == name);
    let (exact, others): (Vec<_>, Vec<_>) = all.into_iter().partition(is_exact);
    let mut matches = exact;
    let accept = !matches.is_empty() || rule == Match::Partial;
    if matches.is_empty() {
        matches = others.into_iter().filter(|c| label(c).contains(&name)).collect();
    }
    if matches.is_empty() {
        bail!("no channel or direct message matches {wanted}");
    }
    if accept && matches.len() == 1 {
        return Ok(matches.remove(0));
    }
    let list: Vec<_> = matches.iter().map(|c| format!("  {}  {}", c.label, c.id)).collect();
    bail!("{wanted} does not name exactly one conversation; use an id or a full name:\n{}", list.join("\n"))
}

fn resolve(slack: &Slack, users: &mut Users, wanted: &str, rule: Match) -> Result<Channel> {
    if is_id(wanted) {
        return Ok(Channel { id: wanted.to_string(), label: wanted.to_string() });
    }
    find(channels(slack, users)?, wanted, rule)
}

fn read_file(path: &Path) -> Result<(String, Vec<u8>)> {
    let name = path.file_name().and_then(|n| n.to_str()).ok_or_else(|| anyhow!("{} has no file name", path.display()))?;
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    Ok((name.to_string(), bytes))
}

// The sender chose the name, so it must not leave the output directory. The id in front keeps the
// many files called image.png apart.
fn local_name(id: &str, name: &str) -> String {
    let safe: String = name.chars().map(|c| if c.is_control() || c == '/' { '_' } else { c }).collect();
    format!("{id}-{safe}")
}

fn download(slack: &Slack, channel: &str, ts: &str, out: &Path) -> Result<()> {
    let messages = slack.pages("conversations.replies", &[("channel", channel), ("ts", ts)], "messages", usize::MAX)?;
    let message = messages.iter().find(|m| text(m, "ts") == ts).ok_or_else(|| anyhow!("no message with ts {ts}"))?;
    let files = message["files"].as_array().filter(|f| !f.is_empty()).ok_or_else(|| anyhow!("that message has no files"))?;
    fs::create_dir_all(out).with_context(|| format!("creating {}", out.display()))?;
    let mut failed = 0;
    for file in files {
        let id = text(file, "id");
        let result = (|| {
            // A file from a Slack Connect channel arrives without its details.
            let info = match text(file, "file_access") {
                "check_file_info" => slack.call("files.info", &[("file", id)])?["file"].take(),
                _ => file.clone(),
            };
            let path = out.join(local_name(id, text(&info, "name")));
            let bytes = slack.download(text(&info, "url_private"), &path)?;
            println!("{}  ({bytes} bytes)", path.display());
            anyhow::Ok(())
        })();
        if let Err(e) = result {
            eprintln!("{id} {}: {e:#}", clean(text(file, "name")));
            failed += 1;
        }
    }
    if failed > 0 {
        bail!("{failed} of {} files failed", files.len());
    }
    Ok(())
}

fn main() -> Result<()> {
    // Rust ignores SIGPIPE, so println! panics when a reader such as head closes the pipe.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    let cli = Cli::parse();
    let connect = || Slack::connect(cli.workspace.as_deref());
    match cli.cmd {
        Cmd::Login => slack::login()?,
        Cmd::Workspaces => {
            for name in slack::tokens()?.keys() {
                println!("{name}");
            }
        }
        Cmd::Channels => {
            let slack = connect()?;
            for c in channels(&slack, &mut Users::new(&slack))? {
                println!("{:40}  {}", c.label, c.id);
            }
        }
        Cmd::Read { channel, count, thread } => {
            let slack = connect()?;
            let mut users = Users::new(&slack);
            let channel = resolve(&slack, &mut users, &channel, Match::Partial)?.id;
            let messages = match thread {
                Some(ts) => {
                    slack.pages("conversations.replies", &[("channel", &channel), ("ts", &ts)], "messages", usize::MAX)?
                }
                None => {
                    let mut recent =
                        slack.pages("conversations.history", &[("channel", &channel)], "messages", count as usize)?;
                    recent.reverse();
                    recent
                }
            };
            for message in &messages {
                show(message, &mut users);
            }
        }
        Cmd::Search { query, count } => {
            let slack = connect()?;
            let params = [
                ("query", query.as_str()),
                ("channel_types", "public_channel,private_channel,mpim,im"),
                ("limit", &count.to_string()),
            ];
            let body = slack.call("assistant.search.context", &params)?;
            let mut users = Users::new(&slack);
            for m in body["results"]["messages"].as_array().into_iter().flatten() {
                let ts = text(m, "message_ts");
                let author = match text(m, "author_name") {
                    "" => users.name(text(m, "author_user_id")),
                    name => name.to_string(),
                };
                let heading = format!("{}  {author}  {}  {}  {ts}", time(ts), text(m, "channel_name"), text(m, "channel_id"));
                print_message(&heading, &render(text(m, "content"), &mut |id| users.name(id)));
            }
        }
        Cmd::Download { channel, ts, out } => {
            let slack = connect()?;
            let channel = resolve(&slack, &mut Users::new(&slack), &channel, Match::Partial)?.id;
            download(&slack, &channel, &ts, &out)?;
        }
        Cmd::Send { channel, message, thread, attach } => {
            let files = attach.iter().map(|path| read_file(path)).collect::<Result<Vec<_>>>()?;
            let slack = connect()?;
            let channel = resolve(&slack, &mut Users::new(&slack), &channel, Match::FullName)?;
            let escaped = message.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
            let mut uploaded = Vec::new();
            for (name, bytes) in files {
                uploaded.push(json!({ "id": slack.upload(&name, bytes)?, "title": name }));
            }
            let file_list = Value::from(uploaded).to_string();
            let (method, mut params) = if attach.is_empty() {
                ("chat.postMessage", vec![("channel", channel.id.as_str()), ("text", &escaped)])
            } else {
                let params = vec![("channel_id", channel.id.as_str()), ("initial_comment", &escaped), ("files", &file_list)];
                ("files.completeUploadExternal", params)
            };
            if let Some(ts) = &thread {
                params.push(("thread_ts", ts));
            }
            let body = slack
                .call(method, &params)
                .map_err(|e| anyhow!("{e:#}\nAfter a timeout, read the channel before you send again."))?;
            if attach.is_empty() {
                println!("Sent to {}  {}", channel.label, text(&body, "ts"));
            } else {
                println!("Sent to {} with {} file(s)", channel.label, attach.len());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_slack_markup() {
        let raw = "<@U1> see <https://a.example|docs> in <#C1|general> <!here> a &lt; b &amp;amp; <https://b.example>";
        assert_eq!(
            render(raw, &mut |id| format!("name-{id}")),
            "@name-U1 see docs (https://a.example) in #general @here a < b &amp; https://b.example"
        );
        assert_eq!(render("a\u{1b}[2Jb", &mut |id| id.to_string()), "a[2Jb");
    }

    #[test]
    fn finds_one_channel_or_refuses() {
        let found = |wanted: &str, rule| {
            let all = [("C1", "#dev"), ("C2", "#dev-ops"), ("C3", "#canada"), ("D1", "@Ada Lovelace"), ("D2", "@Sam"), ("D3", "@Sam")]
                .map(|(id, label)| Channel { id: id.into(), label: label.into() });
            find(all.into(), wanted, rule).map(|c| c.id).ok()
        };
        assert_eq!(found("dev", Match::Partial).as_deref(), Some("C1"));
        assert_eq!(found("lovelace", Match::Partial).as_deref(), Some("D1"));
        assert_eq!(found("ada", Match::Partial), None);
        assert_eq!(found("sales", Match::Partial), None);

        assert_eq!(found("@ada lovelace", Match::FullName).as_deref(), Some("D1"));
        assert_eq!(found("#Dev", Match::FullName).as_deref(), Some("C1"));
        for refused in ["dev", "canada", "lovelace", "@Sam"] {
            assert_eq!(found(refused, Match::FullName), None, "{refused}");
        }
    }

    #[test]
    fn a_file_name_stays_in_the_output_directory() {
        assert_eq!(local_name("F1", "../../etc/passwd"), "F1-.._.._etc_passwd");
        assert_eq!(local_name("F1", "a\u{1b}b.png"), "F1-a_b.png");
    }

    #[test]
    fn capitals_are_not_an_id() {
        assert!(is_id("C012AB3CD"));
        assert!(!is_id("CHRISTOPHER"));
    }
}
