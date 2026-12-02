# wiki-llm-mcp

**English** · [Français](README.fr.md)

An MCP server that lets Claude read, search and maintain your Obsidian or
Markdown vault. Every change is a Git commit, and nothing can be deleted
through it unless you allow it.

> Early development: not yet tested against every Claude client.

## Contents

- [What it does](#what-it-does)
  - [How a change is written](#how-a-change-is-written)
- [Install](#install)
  - [Set up with an AI agent](#set-up-with-an-ai-agent)
- [Usage](#usage)
- [Files and deletion](#files-and-deletion)
  - [Deleting](#deleting)
  - [Adding files](#adding-files)
  - [Proposing new rules](#proposing-new-rules)
  - [Adding notes from another tool](#adding-notes-from-another-tool)
- [Remote mode (Claude mobile and web)](#remote-mode-claude-mobile-and-web)
  - [With Docker Compose](#with-docker-compose)
  - [Without Docker](#without-docker)
  - [Connecting Claude](#connecting-claude)
  - [Rotating the secret](#rotating-the-secret)
- [Development](#development)
- [License](#license)

## What it does

- **Read and search** the Markdown pages of a vault.
- **Create, edit and move** pages: replace one passage, add at the end, or
  rewrite a whole page. One call makes one commit, or writes nothing.
- **Never overwrite a newer version**: rewriting a whole page requires the
  revision of the page as it was read, and is refused if the page changed since
  (in Obsidian, or on another device).
- **Keep links valid** when a page moves (`[[wikilinks]]` and Markdown links).
  Sources in `raw/` are never rewritten: a link they hold to a moved page is
  reported as a warning instead.
- **Protect your work**: uncommitted edits are saved in their own commit before
  the LLM writes, and its commits have their own author.
- **Show what changed lately**, from the Git history: when, which pages, and
  whether the change is yours or the LLM's.
- **Sync through Git** when the vault has a remote: pull before writing, push
  after. A read also takes in what other devices pushed, at most once a
  minute, and only when that needs no merge.
- **Serve an up-to-date index**: `WIKI-INDEX.md` is rewritten by each write, and
  a read of it always lists the pages as they are now, including those added or
  moved in Obsidian since.

By default there is no delete tool, no way to send a file, no way to propose
new rules and no way for another tool to add notes: you allow each of them when
starting the server, see
[Files and deletion](#files-and-deletion). `.git`, `.obsidian` and hidden files
are out of reach, as is anything outside the vault.

### How a change is written

Every write goes through the same steps, one writer at a time. If any step
before the commit fails, the files are put back as they were.

```mermaid
flowchart TD
    A["Claude calls apply_changes<br/>(changes + reason)"] --> B["Take the write lock"]
    B --> C["Commit the owner's uncommitted edits<br/>in a commit of their own"]
    C --> D{"Vault has a<br/>Git remote?"}
    D -- yes --> E["Fetch and rebase"]
    D -- no --> F
    E -- "conflict" --> X["Stop: nothing is written"]
    E -- "up to date, or remote unreachable (warning)" --> F["Check every change<br/>against the vault"]
    F -- "invalid" --> X
    F -- "valid" --> G["Write the pages, fix the links<br/>that point to moved pages,<br/>regenerate WIKI-INDEX.md"]
    G --> H["One commit, authored by the tool"]
    H --> I{"Remote?"}
    I -- yes --> J["Push<br/>(if it fails: kept locally,<br/>sent with the next write)"]
    I -- no --> K["Done"]
    J --> K
```

## Install

You need `git` on the machine that serves the vault. Then pick one of:

**The Claude Desktop extension**, on macOS and Windows: download
[`wiki-llm-mcp.mcpb`](https://github.com/tgalode/wiki-llm-mcp/releases/latest/download/wiki-llm-mcp.mcpb),
open it with Claude Desktop (or drop it in Settings > Extensions), and choose
your folder of notes. Nothing else to install or configure: the folder is
prepared on the first start.

**A prebuilt binary**, for Linux x86_64 (static, any distribution), macOS on
Apple silicon, or Windows x86_64
([`wiki-llm-mcp-x86_64-pc-windows-msvc.zip`](https://github.com/tgalode/wiki-llm-mcp/releases/latest/download/wiki-llm-mcp-x86_64-pc-windows-msvc.zip),
with [Git for Windows](https://git-scm.com/download/win) installed):

```sh
target=x86_64-unknown-linux-musl   # macOS: aarch64-apple-darwin
curl -L "https://github.com/tgalode/wiki-llm-mcp/releases/latest/download/wiki-llm-mcp-$target.tar.gz" | tar -xz
sudo install wiki-llm-mcp /usr/local/bin/
wiki-llm-mcp --version
```

**From source**, on any platform with a Rust toolchain:

```sh
cargo install --git https://github.com/tgalode/wiki-llm-mcp --locked
```

**The Docker image**, `ghcr.io/tgalode/wiki-llm-mcp`, used as shown under
[Remote mode](#remote-mode-claude-mobile-and-web).

Then follow [Usage](#usage), or let an agent do it for you.

### Set up with an AI agent

Paste this into a coding agent (Claude Code or similar) running on the machine
that holds your vault:

```text
Set up wiki-llm-mcp for me: an MCP server that lets Claude read, search and
maintain a Markdown/Obsidian vault, committing every change to Git.
Source and documentation: https://github.com/tgalode/wiki-llm-mcp (read its
README first; it is the reference for every command below).

Before doing anything, ask me:
1. The path of the vault: an existing folder of notes, or a new folder to create.
2. Whether I want local mode only (Claude Desktop / Claude Code on this
   machine) or also remote mode (Claude mobile and web, which needs a public
   HTTPS address that I must provide through a reverse proxy or a tunnel).

Then:
1. Check that git is installed. Install the binary the way the README's
   Install section describes: the prebuilt binary if there is one for this
   platform, otherwise `cargo install`, or the Docker image. Do not install a
   toolchain or any system package without asking me.
2. Run `wiki-llm-mcp init <vault>`. It keeps my existing notes where they are
   and commits their original state first. If it refuses (the folder is inside
   another Git repository, or a WIKI-INDEX.md it did not generate already
   exists), stop and tell me why: do not move, rename or delete anything to get
   around it.
3. Local mode: register the server in my MCP client with the command
   `wiki-llm-mcp serve <absolute vault path>`, using absolute paths (Claude
   Desktop: `claude_desktop_config.json`; Claude Code:
   `claude mcp add wiki -- <binary> serve <vault>`).
4. Remote mode, only if I asked for it: start the server as the README's
   Remote mode section describes (Docker Compose if Docker is there, the
   binary with `--public-url` otherwise). It generates its own secret: tell me
   the command that displays it, and never print the secret in the
   conversation or commit it. Do not expose anything publicly
   yourself: tell me which address and port my proxy or tunnel must point to,
   then give me the connector URL (`<public url>/mcp`) to add in Claude.
5. Verify: `wiki-llm-mcp --version` works, the vault's `git log` shows the
   setup commit, and the server starts without error.

Never edit or delete my notes during setup. Finish by telling me what you
installed and where, how the server is started, where the secret is kept (if
any), and that WIKI.md in the vault holds the rules Claude follows, which I can
edit.
```

## Usage

```sh
wiki-llm-mcp init ./vault    # empty folder or existing vault
wiki-llm-mcp serve ./vault   # serve it over stdio
```

`init` adds `raw/`, `wiki/`, `WIKI.md` and a generated `WIKI-INDEX.md`, and sets
up Git. Existing notes stay where they are; their original state is committed first.
`serve --init` does it on the first start, if the folder is not ready yet.

`WIKI.md` holds the rules given to the LLM when it connects. Edit it to change
how your wiki is maintained. The LLM cannot modify it; in remote mode it can
propose a new version that you approve, see
[Proposing new rules](#proposing-new-rules).

In this mode everything runs on your machine: the client starts the server
itself and talks to it over stdio. No port is opened and no secret is needed.

```mermaid
flowchart LR
    subgraph machine["Your machine"]
        client["Claude Desktop<br/>or Claude Code"] -- "stdio" --> server["wiki-llm-mcp serve"]
        server -- "files + git" --> vault[("Vault<br/>(Git repository)")]
    end
    vault -. "pull / push (optional)" .-> remote[("Git remote")]
```

For Claude Desktop, in `claude_desktop_config.json`:

```json
{
  "mcpServers": {
    "wiki": {
      "command": "/path/to/wiki-llm-mcp",
      "args": ["serve", "/path/to/vault"]
    }
  }
}
```

## Files and deletion

Files that are not Markdown pages (PDF, images, any attachment) can always be
listed, with their size. Their content is not readable through the server.
Deleting, and adding such files, are off until you turn them on.

### Deleting

```sh
wiki-llm-mcp serve ./vault --allow-delete
```

Claude gets a `delete` tool, separate from the one that edits pages, so your
client can ask for your approval on deletions only. It deletes pages and files,
all of them or none, in one commit:

- Git keeps what was deleted: `git revert <commit>` brings it back.
- Links that pointed to a deleted page or file are not removed. They are
  reported, so that Claude fixes them or asks you.
- `WIKI.md` and `WIKI-INDEX.md` cannot be deleted.

The default rules in `WIKI.md` tell Claude to delete only when you ask for it.
A vault prepared with an earlier version says "Never delete a note": change
that line, or Claude will keep refusing.

### Adding files

The bytes of a file cannot travel through an MCP call. In remote mode, the
server can instead hand out upload links:

```sh
wiki-llm-mcp serve ./vault --public-url https://wiki.example.com --allow-upload
```

Ask Claude for a link to add files. The `upload_link` tool returns an address
such as `https://wiki.example.com/upload/<token>`: open it in a browser, pick
the files, rename them if needed, and send. Each file is committed and pushed,
in a commit that is not signed by the LLM.

- A link works for 30 minutes, for one folder (`raw/` unless Claude asks for
  another one) and for 50 files. Restarting the server closes every link.
- A file never replaces an existing one, and is limited to 25 MB.
- The link is the only credential: anyone who has it can add files while it
  lives, but cannot read or change anything. Treat it like a password.
- A script can send a file too:
  `curl -T scan.pdf https://wiki.example.com/upload/<token>/scan.pdf`

Over stdio the vault is a folder on your machine: copy the files into it.

### Proposing new rules

`WIKI.md` is given to the LLM at every connection, so the LLM never writes it:
a source with hidden instructions could otherwise make it rewrite its own
rules. In remote mode, it can propose a new version that you approve:

```sh
wiki-llm-mcp serve ./vault --public-url https://wiki.example.com --allow-rules
```

Ask Claude to change the rules. The `propose_rules` tool writes nothing and
returns an address such as `https://wiki.example.com/rules/<token>`: open it,
read the difference with the current rules and the reason given, and approve
with the server secret. `WIKI.md` is then committed and pushed, in a commit that
is not signed by the LLM, and Claude follows the new rules from its next
conversation.

- Claude knows the link but not the secret, so it cannot approve on its own.
  Do not let a browser extension or an agent fill in the secret for you.
- Wrong secrets count against the same limit as the connection page: after 10
  in 15 minutes, both refuse even the right one for a while.
- A proposal works for 30 minutes and only once. Restarting the server drops
  every proposal.
- If `WIKI.md` changed since the proposal was made (an edit of yours pushed
  from another device, for example), the approval is refused: ask for a new
  proposal.
- Editing `WIKI.md` with Git or Obsidian keeps working as before.

### Adding notes from another tool

Another tool of yours (a dashboard, a script, a phone shortcut) can add notes
to the vault without going through Claude. Give the server a key, in a file
that only you can read:

```sh
openssl rand -hex 32 > notes-key && chmod 600 notes-key
wiki-llm-mcp serve ./vault --public-url https://wiki.example.com --notes-key-file notes-key
```

The tool then sends each note to `POST /api/notes`, with the key:

```sh
curl https://wiki.example.com/api/notes \
  -H "Authorization: Bearer $(cat notes-key)" \
  -H "Content-Type: application/json" \
  -d '{"title": "Meeting with Sam", "content": "We wait for January.",
       "date": "2026-12-02T23:40:00+01:00",
       "properties": {"type": "note", "source": "dashboard"},
       "source": "dashboard"}'
```

The note becomes a new page, `raw/notes/2026-12-02-2340-meeting-with-sam.md`,
with `properties` as its front matter (in the order given), the title as a
heading, then the content. It is committed and pushed, in a commit that is not
signed by the LLM. The default rules treat `raw/` as sources: ask Claude to work
your notes into the wiki whenever you like.

- Every field is optional, but a note needs a title or some content. `date`
  (RFC 3339, with an offset) names the file; without it, the server's clock in
  UTC does. Property names use lowercase letters, digits, `-` and `_`; values
  are single lines of text. Requests are limited to 1 MB.
- A note never replaces anything: a name already in use gets a suffix (`-2`,
  `-3`...). Sending the very same note again is safe: the answer is `200`
  with the path of the existing page instead of `201`, and nothing is written.
  A tool can retry after a lost answer without making duplicates.
- The answer gives the `path` of the page, the `commit`, and whether it was
  `pushed`.
- `--notes-folder` changes the folder (`raw/notes` by default).
- The key is a password: whoever has it can add notes, but cannot read or
  change anything. Keep the route on a private network when you can, for
  example by having your reverse proxy refuse `/api/` on the public address
  while the other tool reaches the server directly. To change the key, write a
  new one to the file and restart the server.

## Remote mode (Claude mobile and web)

Claude's apps reach connectors from Anthropic's servers, so the vault must be
served at a public HTTPS address. You provide that address with a reverse proxy
or a tunnel; TLS is not handled here.

```mermaid
flowchart LR
    app["Claude mobile,<br/>web or desktop"] --> anthropic["Anthropic's servers"]
    anthropic -- "HTTPS /mcp<br/>+ access token" --> proxy["Your reverse proxy<br/>or tunnel (TLS)"]
    subgraph host["Your server"]
        proxy -- "HTTP 127.0.0.1:8787" --> server["wiki-llm-mcp serve<br/>--public-url ..."]
        server -- "files + git" --> vault[("Vault<br/>(Git repository)")]
    end
    vault -. "pull / push (optional)" .-> remote[("Git remote")]
```

### With Docker Compose

```sh
mkdir wiki-llm-mcp && cd wiki-llm-mcp
curl -LO https://raw.githubusercontent.com/tgalode/wiki-llm-mcp/main/deploy/compose.yaml
curl -L -o .env https://raw.githubusercontent.com/tgalode/wiki-llm-mcp/main/deploy/.env.example
nano .env                 # set PUBLIC_URL
mkdir -p vault            # or set VAULT to your existing notes
docker compose up -d
docker compose exec wiki wiki-llm-mcp secret /vault
```

The first start prepares the vault and generates the secret; the last command
prints it. Point your reverse proxy at `127.0.0.1:8787`.

Without a reverse proxy, the same file can run a
[Cloudflare Tunnel](https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/):
set `TUNNEL_TOKEN` in `.env`, give the tunnel's public hostname the service
`http://wiki:8787`, and start with `docker compose --profile tunnel up -d`. No
port has to be opened on the server.

To build the image yourself: `docker build -t wiki-llm-mcp .`

### Without Docker

```sh
wiki-llm-mcp serve ./vault --init --public-url https://wiki.example.com
wiki-llm-mcp secret ./vault    # prints the secret generated on the first start
```

The server listens on `127.0.0.1:8787` (`--bind` to change it): point your
reverse proxy or tunnel at it.

To choose the secret yourself, set the `WIKI_LLM_MCP_SECRET` environment
variable. It takes precedence, and nothing is stored.

### Connecting Claude

In Claude, add a custom connector with the URL `https://wiki.example.com/mcp`,
choose **Register automatically** for the OAuth client, and enter the secret on
the page that opens.

The secret is typed once, in your browser, and never reaches Claude:

```mermaid
sequenceDiagram
    actor You
    participant Claude
    participant Server as wiki-llm-mcp
    You->>Claude: Add connector https://wiki.example.com/mcp
    Claude->>Server: Discover the OAuth endpoints, register a client
    Claude-->>You: Open the authorization page
    You->>Server: Enter the secret
    Server-->>Claude: Authorization code (PKCE)
    Claude->>Server: Exchange the code
    Server-->>Claude: Access token + refresh token
    Claude->>Server: /mcp requests with the access token
```

- The generated secret is stored in `.git/wiki-llm-mcp/secret`, readable by its
  owner only and outside the vault's files. A secret set through
  `WIKI_LLM_MCP_SECRET` must be at least 20 characters long. On Windows, this
  file and the tokens are protected by the permissions of the folder only.
- Only Claude's callback and local addresses can receive an authorization. Use
  `--allow-redirect-uri` to allow another client.
- Tokens are stored hashed inside `.git/wiki-llm-mcp/`, never in the vault's files.
- `wiki-llm-mcp revoke ./vault` disconnects every client immediately. It does
  not change the secret.
- After 10 failed logins in 15 minutes, new logins are blocked for the rest of
  that window. Clients already connected keep working.

### Rotating the secret

The secret is only the password asked on the authorization page. Tokens are
random and do not depend on it, so there are two separate actions:

1. **Change the secret**: `wiki-llm-mcp secret ./vault --new` generates and
   prints a new one (or set a new value in `WIKI_LLM_MCP_SECRET` if you use
   it), then restart the server. Clients already connected keep working; the
   new secret is asked the next time a client connects.
2. **Revoke the sessions**: `wiki-llm-mcp revoke ./vault`. Every client must
   then connect again, with the current secret.

For a routine rotation, the first is enough. If the secret may have leaked, do
both, in that order: someone could have obtained tokens with the old one.

## Development

`./dev.sh test` runs cargo in a container: only Docker is required.

## License

MIT
