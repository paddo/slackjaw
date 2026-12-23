# slackjaw

Slack from the command line, as yourself, across several workspaces.

> slackjaw is an independent tool. It is not created by, affiliated with, or supported by Slack Technologies, LLC. Slack is a trademark of Slack Technologies, LLC.

## Install

It needs macOS or Linux, and Rust 1.88 or later.

```sh
cargo install slackjaw --locked
```

From source:

```sh
git clone https://github.com/paddo/slackjaw && cd slackjaw
cargo install --path . --locked
```

Both install `~/.cargo/bin/slackjaw`; put that folder on your PATH.

## Add a workspace

Each workspace gets its own Slack app. An app that is shared between workspaces is limited to one read per minute and cannot search.

1. Run `slackjaw login`. The browser opens Slack with [the app manifest](manifest.json) filled in.
2. Pick the workspace and create the app. Slack installs it for you, unless an admin must approve it first.
3. When Slack says **slackjaw is ready!**, click **Your app credentials** to expand it.
4. Copy the **User token** (`xoxp-...`), not the App token, and paste it into the terminal. Ignore the steps that Slack shows below it.

If you closed that window or already created the app, open the app from <https://api.slack.com/apps>, click **Install App** in the left sidebar and copy the **User OAuth Token**.

Repeat for each workspace. The tokens are in `~/.config/slackjaw/tokens.json` (mode 0600). To remove a workspace, delete its app in Slack and its entry in that file. Keep the file valid JSON: the last entry has no comma after it.

## Use

```sh
slackjaw workspaces
slackjaw -w acme channels
slackjaw -w acme read general -n 50
slackjaw -w acme read general -t 1766412345.123456   # one whole thread
slackjaw -w acme unread                              # marks nothing as read
slackjaw -w acme search "invoice after:2026-12-01"
slackjaw -w acme send "@Ada Lovelace" "On my way"
slackjaw -w acme send "#general" "Done" -t 1766412345.123456
slackjaw -w acme send "#general" "The report" --attach report.pdf
slackjaw -w acme download general 1766412345.123456 --out ~/Downloads
```

`-w` is optional when you have only one workspace. `unread` skips muted conversations and does not find unread replies inside threads, because Slack gives apps no list of them. It checks each conversation in turn, so Slack can slow it down when you have hundreds. `read` and `download` accept part of a name. `send` needs an id or the full name that `channels` lists, so it cannot pick the wrong recipient from a partial match. `-t` takes the ts of the first message in a thread, which `search` shows as `(reply in <ts>)` when it finds a reply. `send` takes Markdown, including tables, task lists and code blocks, up to 12,000 characters; `--plain` sends the text exactly as typed. It cannot notify a whole channel. `download` puts the file id in front of each name and does not overwrite a file.

## Licence

[MIT](LICENSE)
