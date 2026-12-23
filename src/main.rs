mod render;
mod slack;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, Subcommand};
use render::{bold, clean, dim, print_message, text, unsafe_char, width};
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
    /// a name from `workspaces`; optional if you have only one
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
    /// Show recent messages or one thread, oldest first
    Read {
        /// a channel or person, by id or case-insensitive substring
        channel: String,
        /// how many messages
        #[arg(short = 'n', long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..))]
        count: u32,
        /// show the whole thread that starts with this ts
        #[arg(short, long, value_name = "TS", conflicts_with = "count")]
        thread: Option<String>,
    },
    /// Show the unread messages of every conversation; marks nothing as read
    Unread {
        /// how many messages from each conversation, at most 100
        #[arg(short = 'n', long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=100))]
        count: u32,
    },
    /// Search messages in every conversation you can see
    Search {
        /// words and Slack filters, such as after:2026-12-01 or in:<#C012AB3CD>
        query: String,
        /// how many messages, at most 20
        #[arg(short = 'n', long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=20))]
        count: u32,
    },
    /// Send a message as yourself
    Send {
        /// an id or a full name from `channels`, such as "#general"
        channel: String,
        /// the text, in Markdown
        message: String,
        /// reply in the thread that starts with this ts
        #[arg(short, long, value_name = "TS")]
        thread: Option<String>,
        /// attach a file; repeat for more
        #[arg(long, value_name = "FILE")]
        attach: Vec<PathBuf>,
        /// send the text exactly as typed, not as Markdown
        #[arg(long)]
        plain: bool,
    },
    /// Save the files of one message
    Download {
        /// a channel or person, by id or case-insensitive substring
        channel: String,
        /// the last field of the message's heading in `read`
        ts: String,
        /// the folder to save in
        #[arg(long, value_name = "DIR", default_value = ".")]
        out: PathBuf,
    },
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
    handles: HashMap<String, String>,
}

impl<'a> Users<'a> {
    fn new(slack: &'a Slack) -> Self {
        Self { slack, names: HashMap::new(), handles: HashMap::new() }
    }

    fn load_all(&mut self) -> Result<()> {
        let users = self.slack.pages("users.list", &[], "members", usize::MAX)?;
        for user in &users {
            let name = user_name(user);
            self.names.insert(text(user, "id").to_string(), name.clone());
            self.handles.insert(text(user, "name").to_string(), name);
        }
        Ok(())
    }

    fn bot_name(&mut self, id: &str) -> String {
        if id.is_empty() {
            return "?".to_string();
        }
        if let Some(name) = self.names.get(id) {
            return name.clone();
        }
        let name = match self.slack.call("bots.info", &[("bot", id)]) {
            Ok(body) => text(&body["bot"], "name").to_string(),
            Err(_) => "bot".to_string(),
        };
        self.names.insert(id.to_string(), name.clone());
        name
    }

    // Slack names a group message after its members' handles: mpdm-ada--sam--me-1.
    fn group(&self, name: &str, me: &str) -> String {
        let handles = name.strip_prefix("mpdm-").and_then(|rest| rest.rsplit_once('-')).map_or(name, |(handles, _)| handles);
        let others = handles.split("--").filter(|handle| *handle != me);
        others.map(|h| self.handles.get(h).map_or(h, String::as_str)).collect::<Vec<_>>().join(", ")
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

fn one_line(s: &str) -> String {
    clean(s).replace('\n', " ")
}

fn show(message: &Value, users: &mut Users, channel: Option<&Channel>) {
    let author = match (text(message, "user"), text(message, "username")) {
        ("", "") => one_line(&users.bot_name(text(message, "bot_id"))),
        ("", name) => one_line(name),
        (id, _) => one_line(&users.name(id)),
    };
    let ts = text(message, "ts");
    let replies = match message["reply_count"].as_u64() {
        Some(1) => "(1 reply)".to_string(),
        Some(n) if n > 0 => format!("({n} replies)"),
        _ => String::new(),
    };
    let body = render::body(message, &mut |id| users.name(id));
    let (label, id) = channel.map_or(("", ""), |c| (&c.label, &c.id));
    print_message(&[&dim(&time(ts)), &bold(&author), label, &dim(&replies), &dim(id), &dim(ts)], &body);
}

struct Channel {
    id: String,
    label: String,
}

fn channels(slack: &Slack, users: &mut Users, skip_muted: bool) -> Result<Vec<Channel>> {
    let params = [
        ("types", "public_channel,private_channel,mpim,im"),
        ("exclude_archived", "true"),
        ("exclude_muted", if skip_muted { "true" } else { "false" }),
    ];
    let found = slack.pages("users.conversations", &params, "channels", usize::MAX)?;
    users.load_all()?;
    let me = slack.call("auth.test", &[])?;
    let mut all: Vec<Channel> = found
        .iter()
        .map(|c| Channel {
            id: text(c, "id").to_string(),
            label: match text(c, "user") {
                // Anyone can name a channel mpdm-ada-1, so the name alone does not make it a group message.
                "" if c["is_mpim"] == true => format!("@{}", one_line(&users.group(text(c, "name"), text(&me, "user")))),
                "" => format!("#{}", one_line(text(c, "name"))),
                user => format!("@{}", one_line(&users.name(user))),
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

fn thread_of(permalink: &str) -> Option<String> {
    let url = reqwest::Url::parse(permalink).ok()?;
    url.query_pairs().find(|(key, _)| key == "thread_ts").map(|(_, ts)| clean(&ts))
}

#[derive(Default)]
struct Unread {
    messages: Vec<Value>,
    more: bool,
}

// The newest 100 at most, oldest first.
fn unread_messages(slack: &Slack, id: &str) -> Result<Unread> {
    let info = match slack.call("conversations.info", &[("channel", id)]) {
        // Slack lists the Slackbot conversation but does not let an app read it.
        Err(e) if e.to_string().ends_with("channel_not_found") => return Ok(Unread::default()),
        info => info?,
    };
    let channel = &info["channel"];
    if channel["unread_count_display"] == 0 {
        return Ok(Unread::default());
    }
    let mut body = slack.call("conversations.history", &[("channel", id), ("limit", "100")])?;
    let mut messages: Vec<Value> = body["messages"].as_array_mut().map(std::mem::take).unwrap_or_default();
    let fetched = messages.len();
    // Every ts has the same number of digits, so text order is time order.
    messages.retain(|m| text(m, "ts") > text(channel, "last_read"));
    let more = messages.len() == fetched && body["has_more"] == true;
    messages.retain(|m| !["channel_join", "channel_leave", "group_join", "group_leave"].contains(&text(m, "subtype")));
    messages.reverse();
    Ok(Unread { messages, more })
}

fn unread(slack: &Slack, count: usize) -> Result<()> {
    let mut users = Users::new(slack);
    let all = channels(slack, &mut users, true)?;
    let mut found = Vec::new();
    for group in all.chunks(8) {
        found.extend(std::thread::scope(|scope| {
            let tasks: Vec<_> = group.iter().map(|c| scope.spawn(|| unread_messages(slack, &c.id))).collect();
            tasks.into_iter().map(|task| task.join().expect("unread thread panicked")).collect::<Result<Vec<_>>>()
        })?);
    }
    if found.iter().all(|unread| unread.messages.is_empty() && !unread.more) {
        eprintln!("No unread messages.");
    }
    for (channel, Unread { messages, more }) in all.iter().zip(&found) {
        let shown = &messages[messages.len().saturating_sub(count)..];
        if *more || shown.len() < messages.len() {
            eprintln!("{}: older unread messages are not shown", channel.label);
        }
        for message in shown {
            show(message, &mut users, Some(channel));
        }
    }
    Ok(())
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
    let named = !matches.is_empty();
    if !named {
        matches = others.into_iter().filter(|c| label(c).contains(&name)).collect();
    }
    if matches.is_empty() {
        bail!("no channel or direct message matches {wanted}");
    }
    if matches.len() == 1 && (named || rule == Match::Partial) {
        return Ok(matches.remove(0));
    }
    let list: Vec<_> = matches.iter().map(|c| format!("  {}  {}", c.label, c.id)).collect();
    let problem = if !named && rule == Match::FullName {
        format!("\"{wanted}\" is only part of a name; send needs a full name or an id")
    } else {
        format!("\"{wanted}\" matches {} conversations; use an id", list.len())
    };
    bail!("{problem}:\n{}", list.join("\n"))
}

fn resolve(slack: &Slack, users: &mut Users, wanted: &str, rule: Match) -> Result<Channel> {
    if is_id(wanted) {
        return Ok(Channel { id: wanted.to_string(), label: wanted.to_string() });
    }
    find(channels(slack, users, false)?, wanted, rule)
}

fn message_blocks(message: &str, plain: bool) -> Value {
    if plain {
        let line = json!({ "type": "text", "text": message });
        return json!([{ "type": "rich_text", "elements": [{ "type": "rich_text_section", "elements": [line] }] }]);
    }
    // A typed @channel is only text, but <!channel> and its variants notify people. <!-- is left alone.
    let mut quiet = String::new();
    for (i, part) in message.split("<!").enumerate() {
        if i > 0 {
            quiet.push_str(if part.starts_with(|c: char| c.is_alphabetic()) { "&lt;!" } else { "<!" });
        }
        quiet.push_str(part);
    }
    json!([{ "type": "markdown", "text": quiet }])
}

fn read_file(path: &Path) -> Result<(String, Vec<u8>)> {
    let name = path.file_name().and_then(|n| n.to_str()).ok_or_else(|| anyhow!("{} has no file name", path.display()))?;
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    Ok((name.to_string(), bytes))
}

// The sender chose the name, so it must not leave the output directory. The id in front keeps the
// many files called image.png apart.
fn local_name(id: &str, name: &str) -> String {
    let safe: String = name.chars().map(|c| if unsafe_char(c) || c == '/' { '_' } else { c }).collect();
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
            slack.download(text(&info, "url_private"), &path)?;
            println!("{}", path.display());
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

fn main() -> std::process::ExitCode {
    // Rust ignores SIGPIPE, so println! panics when a reader such as head closes the pipe.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    match run(Cli::parse()) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<()> {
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
            let all = channels(&slack, &mut Users::new(&slack), false)?;
            let widest = all.iter().map(|c| width(&c.label)).max().unwrap_or(0);
            for c in all {
                println!("{}{}  {}", c.label, " ".repeat(widest - width(&c.label)), dim(&c.id));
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
            if messages.is_empty() {
                eprintln!("No messages.");
            }
            for message in &messages {
                show(message, &mut users, None);
            }
        }
        Cmd::Unread { count } => unread(&connect()?, count as usize)?,
        Cmd::Search { query, count } => {
            let slack = connect()?;
            let params = [
                ("query", query.as_str()),
                ("channel_types", "public_channel,private_channel,mpim,im"),
                ("limit", &count.to_string()),
            ];
            let body = slack.call("assistant.search.context", &params)?;
            let found: Vec<_> = body["results"]["messages"].as_array().into_iter().flatten().collect();
            if found.is_empty() {
                eprintln!("No matches.");
                return Ok(());
            }
            let mut users = Users::new(&slack);
            // Slack names no conversation for a direct message, so the labels come from the channel list.
            let labels: HashMap<_, _> = channels(&slack, &mut users, false)?.into_iter().map(|c| (c.id, c.label)).collect();
            for m in found {
                let ts = text(m, "message_ts");
                let author = match text(m, "author_user_id") {
                    "" => one_line(text(m, "author_name")),
                    id => one_line(&users.name(id)),
                };
                let id = text(m, "channel_id");
                let label = labels.get(id).cloned().unwrap_or_else(|| format!("#{}", one_line(text(m, "channel_name"))));
                let thread = match thread_of(text(m, "permalink")) {
                    Some(parent) if parent != ts => format!("(reply in {parent})"),
                    _ => String::new(),
                };
                let heading = [&dim(&time(ts)), &bold(&author), &label, &dim(&thread), &dim(id), &dim(ts)];
                print_message(&heading.map(String::as_str), &render::mrkdwn(text(m, "content"), &mut |id| users.name(id)));
            }
        }
        Cmd::Download { channel, ts, out } => {
            let slack = connect()?;
            let channel = resolve(&slack, &mut Users::new(&slack), &channel, Match::Partial)?.id;
            download(&slack, &channel, &ts, &out)?;
        }
        Cmd::Send { channel, message, thread, attach, plain } => {
            let files = attach.iter().map(|path| read_file(path)).collect::<Result<Vec<_>>>()?;
            let slack = connect()?;
            let channel = resolve(&slack, &mut Users::new(&slack), &channel, Match::FullName)?;
            let blocks = message_blocks(&message, plain).to_string();
            let mut uploaded = Vec::new();
            for (name, bytes) in files {
                uploaded.push(json!({ "id": slack.upload(&name, bytes)?, "title": name }));
            }
            let file_list = Value::from(uploaded).to_string();
            let (method, mut params) = if attach.is_empty() {
                ("chat.postMessage", vec![("channel", channel.id.as_str()), ("blocks", &blocks)])
            } else {
                let params = vec![("channel_id", channel.id.as_str()), ("blocks", &blocks), ("files", &file_list)];
                ("files.completeUploadExternal", params)
            };
            if let Some(ts) = &thread {
                params.push(("thread_ts", ts));
            }
            let body = slack
                .call(method, &params)
                .map_err(|e| match e.is::<reqwest::Error>() {
                    true => anyhow!("{e:#}\nThe message may have been sent. Read the channel before you send again."),
                    false => e,
                })?;
            if attach.is_empty() {
                println!("Sent to {}  {}", channel.label, text(&body, "ts"));
            } else {
                let files = if attach.len() == 1 { "file" } else { "files" };
                println!("Sent {} {files} to {}", attach.len(), channel.label);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn a_sent_message_cannot_notify_a_channel() {
        let sent = |s: &str| message_blocks(s, false)[0]["text"].as_str().unwrap().to_string();
        assert_eq!(sent("<!channel> <!Here|x> <!group>"), "&lt;!channel> &lt;!Here|x> &lt;!group>");
        assert_eq!(sent("<!-- note --> a < b"), "<!-- note --> a < b");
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
