use serde_json::Value;
use std::{io::IsTerminal, sync::OnceLock};
use unicode_width::UnicodeWidthStr;

const KNOWN_BLOCKS: [&str; 9] =
    ["rich_text", "table", "header", "section", "context", "actions", "markdown", "image", "divider"];

type Names<'a> = &'a mut dyn FnMut(&str) -> String;

pub fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or("")
}

fn list<'a>(value: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    value[key].as_array().into_iter().flatten()
}

// Message text and names come from other people. Control characters can drive the terminal, and
// line separators and direction overrides can make a name or a file type look like another.
pub fn unsafe_char(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

pub fn clean(s: &str) -> String {
    s.chars().filter(|c| matches!(c, '\n' | '\t') || !unsafe_char(*c)).collect()
}

fn terminal() -> bool {
    static TERMINAL: OnceLock<bool> = OnceLock::new();
    *TERMINAL.get_or_init(|| {
        !cfg!(test) && std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
    })
}

fn ansi(s: &str, code: &str) -> String {
    if terminal() && !s.is_empty() { format!("\x1b[{code}m{s}\x1b[0m") } else { s.to_string() }
}

pub fn bold(s: &str) -> String {
    ansi(s, "1")
}

pub fn dim(s: &str) -> String {
    ansi(s, "2")
}

fn mark(s: &str, code: &str, markdown: &str) -> String {
    if terminal() { ansi(s, code) } else { format!("{markdown}{s}{markdown}") }
}

pub fn width(s: &str) -> usize {
    let mut escape = false;
    let visible: String = s
        .chars()
        .filter(|c| {
            let shown = !escape && *c != '\x1b';
            escape = (escape && *c != 'm') || *c == '\x1b';
            shown
        })
        .collect();
    visible.width()
}

fn columns() -> usize {
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    let known = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) } == 0 && size.ws_col > 0;
    // Lines longer than about 100 characters are hard to read in a wide window.
    if known { usize::from(size.ws_col).clamp(40, 100) } else { 80 }
}

fn wrap(line: &str, columns: usize) -> Vec<String> {
    let marker = ["- [x] ", "- [ ] ", "- "].into_iter().find(|m| line.trim_start().starts_with(m)).unwrap_or("");
    let indent = " ".repeat(line.len() - line.trim_start().len() + marker.len());
    let mut lines = vec![String::new()];
    let mut used = 0;
    for word in line.split_inclusive(' ') {
        if used > indent.len() && used + width(word.trim_end()) > columns {
            lines.push(indent.clone());
            used = indent.len();
        }
        lines.last_mut().expect("never empty").push_str(word);
        used += width(word);
    }
    lines
}

// A line that opens and closes on itself is inline code.
fn is_fence(line: &str) -> bool {
    line.trim_start_matches("\x1b[2m").trim_start().strip_prefix("```").is_some_and(|rest| !rest.contains("```"))
}

pub fn print_message(heading: &[&str], body: &str) {
    println!("{}", heading.iter().filter(|part| !part.is_empty()).copied().collect::<Vec<_>>().join("  "));
    let mut code = false;
    for line in body.lines() {
        let fence = is_fence(line);
        code ^= fence;
        if terminal() && !code && !fence && !line.starts_with("| ") {
            for part in wrap(line, columns() - 4) {
                println!("    {part}");
            }
        } else {
            println!("    {line}");
        }
    }
    if terminal() {
        println!();
    }
}

fn link(url: &str, label: &str) -> String {
    if label.is_empty() || url.ends_with(label) { url.to_string() } else { format!("[{label}]({url})") }
}

// Slack's own markup writes mentions and links as <...> and escapes only &, < and >.
pub fn mrkdwn(raw: &str, name: Names) -> String {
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
        } else {
            out.push_str(&link(target, label));
        }
        rest = after;
    }
    out.push_str(rest);
    clean(&out.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&"))
}

fn emoji(element: &Value) -> String {
    let unicode: Option<String> = text(element, "unicode")
        .split('-')
        .map(|hex| u32::from_str_radix(hex, 16).ok().and_then(char::from_u32))
        .collect();
    clean(&unicode.unwrap_or_else(|| format!(":{}:", text(element, "name"))))
}

fn inline(element: &Value, name: Names) -> String {
    let shown = match text(element, "type") {
        "link" => clean(&link(text(element, "url"), text(element, "text"))),
        "user" => format!("@{}", clean(&name(text(element, "user_id")))),
        "channel" => format!("#{}", clean(text(element, "channel_id"))),
        "usergroup" => format!("@{}", clean(text(element, "usergroup_id"))),
        "broadcast" => format!("@{}", clean(text(element, "range"))),
        "emoji" => emoji(element),
        "date" => clean(text(element, "fallback")),
        _ => clean(text(element, "text")),
    };
    if shown.trim().is_empty() {
        return shown;
    }
    [("code", "36", "`"), ("strike", "9", "~~"), ("italic", "3", "_"), ("bold", "1", "**")]
        .iter()
        .filter(|(style, ..)| element["style"][style] == true)
        .fold(shown, |s, (_, code, markdown)| mark(&s, code, markdown))
}

fn inlines(parent: &Value, name: Names) -> String {
    list(parent, "elements").map(|e| inline(e, name)).collect::<String>().trim_matches('\n').to_string()
}

fn quote(s: &str) -> String {
    s.lines().map(|line| format!("{} {line}", dim(">"))).collect::<Vec<_>>().join("\n")
}

fn rich_text(block: &Value, name: Names) -> String {
    let mut parts = Vec::new();
    for element in list(block, "elements") {
        parts.push(match text(element, "type") {
            "rich_text_list" => {
                let indent = "  ".repeat(element["indent"].as_u64().unwrap_or(0).min(8) as usize);
                let first = element["offset"].as_u64().unwrap_or(0).min(1_000_000) + 1;
                let items: Vec<_> = (first..)
                    .zip(list(element, "elements"))
                    .map(|(n, item)| {
                        let bullet = match (item["checked"].as_bool(), text(element, "style")) {
                            (Some(true), _) => "- [x]".to_string(),
                            (Some(false), _) => "- [ ]".to_string(),
                            (_, "ordered") => format!("{n}."),
                            _ => "-".to_string(),
                        };
                        format!("{indent}{bullet} {}", inlines(item, name))
                    })
                    .collect();
                items.join("\n")
            }
            "rich_text_preformatted" => format!("{f}\n{}\n{f}", inlines(element, name), f = dim("```")),
            "rich_text_quote" => quote(&inlines(element, name)),
            _ => inlines(element, name),
        });
    }
    parts.retain(|part| !part.trim().is_empty());
    parts.join("\n")
}

fn table(block: &Value, name: Names) -> String {
    let rows: Vec<Vec<String>> = block["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|row| {
            let cells = row.as_array().into_iter().flatten();
            cells
                .map(|cell| match text(cell, "type") {
                    "rich_text" => rich_text(cell, name).replace('\n', " "),
                    _ => clean(text(cell, "text")),
                })
                .collect()
        })
        .collect();
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    let widths: Vec<usize> =
        (0..columns).map(|i| rows.iter().filter_map(|r| r.get(i)).map(|c| width(c)).max().unwrap_or(0).max(3)).collect();
    let mut lines: Vec<String> = rows
        .iter()
        .map(|row| {
            let cells = widths.iter().enumerate().map(|(i, w)| {
                let cell = row.get(i).map_or("", String::as_str);
                format!("{cell}{}", " ".repeat(w - width(cell)))
            });
            format!("| {} |", cells.collect::<Vec<_>>().join(" | "))
        })
        .collect();
    if !lines.is_empty() {
        lines.insert(1, format!("| {} |", widths.iter().map(|w| "-".repeat(*w)).collect::<Vec<_>>().join(" | ")));
    }
    lines.join("\n")
}

fn text_object(object: &Value, name: Names) -> String {
    if text(object, "type") == "mrkdwn" { mrkdwn(text(object, "text"), name) } else { clean(text(object, "text")) }
}

fn blocks(parent: &Value, name: Names) -> String {
    let mut parts = Vec::new();
    for block in list(parent, "blocks") {
        parts.push(match text(block, "type") {
            "rich_text" => rich_text(block, name),
            "table" => table(block, name),
            "header" if terminal() => bold(&text_object(&block["text"], name)),
            "header" => format!("# {}", text_object(&block["text"], name)),
            "section" => {
                let fields = list(block, "fields").map(|f| text_object(f, name).replace('\n', " "));
                let mut lines: Vec<_> = fields.collect();
                lines.insert(0, text_object(&block["text"], name));
                lines.retain(|line| !line.is_empty());
                lines.join("\n")
            }
            "context" => list(block, "elements").map(|e| text_object(e, name)).collect::<Vec<_>>().join(" "),
            "actions" => {
                let labels = list(block, "elements").map(|e| text_object(&e["text"], name)).filter(|label| !label.is_empty());
                labels.map(|label| format!("[{label}]")).collect::<Vec<_>>().join(" ")
            }
            "markdown" => clean(text(block, "text")),
            "image" => format!("[image: {}]", clean(text(block, "alt_text"))),
            "divider" => dim("---"),
            other => format!("[{}]", clean(other)),
        });
    }
    parts.retain(|part| !part.trim().is_empty());
    parts.join("\n")
}

fn attachment(a: &Value, name: Names) -> String {
    let title = match text(a, "title_link") {
        "" => text(a, "title").to_string(),
        url => link(url, text(a, "title")),
    };
    let mut lines =
        vec![mrkdwn(text(a, "pretext"), name), clean(&title), mrkdwn(text(a, "text"), name), blocks(a, name)];
    lines.extend(list(a, "fields").map(|f| format!("{}: {}", clean(text(f, "title")), mrkdwn(text(f, "value"), name))));
    lines.retain(|line| !line.is_empty());
    if lines.is_empty() {
        lines.push(mrkdwn(text(a, "fallback"), name));
    }
    quote(&lines.join("\n"))
}

pub fn body(message: &Value, name: Names) -> String {
    let mut parts = vec![blocks(message, name)];
    let unknown = list(message, "blocks").any(|b| !KNOWN_BLOCKS.contains(&text(b, "type")));
    if parts[0].is_empty() || unknown {
        parts.push(mrkdwn(text(message, "text"), name));
    }
    // A preview of a web page repeats the link; a shared message or an app's attachment is content.
    let is_preview = |a: &Value| !text(a, "from_url").is_empty() && a["is_msg_unfurl"] != true;
    parts.extend(list(message, "attachments").filter(|a| !is_preview(a)).map(|a| attachment(a, name)));
    parts.extend(list(message, "files").map(|f| format!("[file: {}]", clean(text(f, "name")))));
    parts.retain(|part| !part.trim().is_empty());
    // Slack gives events such as a huddle or a canvas edit a subtype but no text.
    if parts.is_empty() {
        parts.push(format!("[{}]", clean(text(message, "subtype"))));
    }
    parts.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn renders_slack_markup() {
        let raw = "<@U1> see <https://a.example|docs> in <#C1|general> <!here> a &lt; b &amp;amp; <https://b.example>";
        assert_eq!(
            mrkdwn(raw, &mut |id| format!("name-{id}")),
            "@name-U1 see [docs](https://a.example) in #general @here a < b &amp; https://b.example"
        );
        assert_eq!(mrkdwn("a\u{1b}[2Jb", &mut |id| id.to_string()), "a[2Jb");
    }

    #[test]
    fn removes_characters_that_drive_or_mislead_a_terminal() {
        let emoji = json!({"type": "emoji", "name": "x", "unicode": "1b-5b-32-4a"});
        assert_eq!(inline(&emoji, &mut |id| id.to_string()), "[2J");
        assert_eq!(clean("a\u{202e}gnp.exe\u{2066}\u{9b}"), "agnp.exe");
    }

    #[test]
    fn keeps_content_it_does_not_recognise() {
        let message = json!({"text": "real text", "blocks": [{"type": "video"}]});
        assert_eq!(body(&message, &mut |id| id.to_string()), "[video]\nreal text");
        let group = json!({"type": "usergroup", "usergroup_id": "S1"});
        assert_eq!(inline(&group, &mut |id| id.to_string()), "@S1");
        let list = json!({"elements": [{"type": "rich_text_list", "indent": u64::MAX, "offset": u64::MAX, "elements": [
            {"elements": [{"type": "text", "text": "a"}]}]}]});
        assert!(rich_text(&list, &mut |id| id.to_string()).ends_with("- a"));
    }

    #[test]
    fn finds_code_fences() {
        assert!(is_fence("```") && is_fence("```rust") && is_fence("\x1b[2m```\x1b[0m"));
        assert!(!is_fence("```inline```") && !is_fence("text"));
    }

    #[test]
    fn wraps_between_words_and_keeps_the_indent() {
        assert_eq!(wrap("one two three", 8), ["one two ", "three"]);
        assert_eq!(wrap("  - [ ] one two three", 16), ["  - [ ] one two ", "        three"]);
        assert_eq!(wrap("https://example.com/long next", 10), ["https://example.com/long ", "next"]);
    }

    #[test]
    fn renders_blocks_that_the_text_leaves_out() {
        let cell = |s: &str| json!({"type": "raw_text", "text": s});
        let section = |s: &str| json!({"type": "rich_text_section", "elements": [{"type": "text", "text": s}]});
        let message = json!({
            "text": "Title with interactive elements",
            "blocks": [
                {"type": "header", "text": {"type": "plain_text", "text": "Title"}},
                {"type": "rich_text", "elements": [
                    {"type": "rich_text_section", "elements": [
                        {"type": "text", "text": "big", "style": {"bold": true}},
                        {"type": "emoji", "name": "wave", "unicode": "1f44b-1f3fb"},
                        {"type": "text", "text": "\n\n"}]},
                    {"type": "rich_text_list", "style": "ordered", "indent": 1, "elements": [section("a"), section("b")]}]},
                {"type": "table", "rows": [[cell("A"), cell("Name")], [cell("1"), cell("x")]]}],
            "files": [{"name": "a.png"}]
        });
        assert_eq!(
            body(&message, &mut |id| id.to_string()),
            "# Title\n**big**👋🏻\n  1. a\n  2. b\n| A   | Name |\n| --- | ---- |\n| 1   | x    |\n[file: a.png]"
        );
    }
}
