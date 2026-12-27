# About `hq`

My personal AI assitant and productivity platform, composed of the following:
- A server: API, static files
- Chat UI: AI chat bot, progressive web app (PWA)
- The CLI: run commands from the terminal
- AI: tools, agents, and integrations

This is [one-of-one software](https://notes.alexkehayias.com/one-of-one-software/). It's designed from the ground up for one user—me. While the code is available for reference, you may not copy it or use it for any purpose without permission (nor would you want to since it's designed for me).

## Running it

Initialize index:

```
cargo run -p hq-cli -- --init
```

Search notes:

```
cargo run -p hq-cli -- query "testing" --vector
```

Index or re-index:

```
cargo run -p hq-cli -- index --all
```

Run the server:

```
cargo run -p hq-cli -- serve --port 2222
```

Search notes using the server:

```
curl http://localhost:2222/notes/search?query=test&include_similarity=true
```

Run a dev server that reloads on file change:

```
cargo install --locked watchexec-cli
./bin/watch.sh
```

## Python sandbox

The `python` tool and the `python`/`python3` shell builtin run guest code in a
WASM component compiled from `src/ai/tools/python/guest.py`. The ~40 MB
`sandbox.wasm` is not committed: `build.rs` compiles it with
[componentize-py](https://github.com/bytecodealliance/componentize-py) the first
time you build, and again whenever `guest.py` or `sandbox.wit` changes.

The build uses the vendored `bin/uv` (no system install required) to provision
a pinned `componentize-py`; uv downloads a managed Python 3.13 and the wheel on
the first build and caches them. There is no fallback to a system uv. On
platforms the committed binary does not cover (Linux CI/Docker), set `HQ_UV` to
a uv executable. To skip the build entirely, point `HQ_SANDBOX_WASM` at a
prebuilt component.

## Git hooks

A pre-commit hook runs `cargo fmt --all -- --check` and `cargo clippy --all-targets --locked -- -D warnings`, aborting the commit if either fails. Enable it once per clone:

```
./bin/setup-hooks.sh
```

## Docker

Build the image:

```
docker build -t "hq:latest" .
```

Run a container:

```
docker run -p 2222:2222 -d hq:latest
```

## Running on Dokku

1. In the `dokku` server, create the app
2. Create a directory for deploy keys on `dokku` under `/var/lib/dokku/data/storage/hq/.ssh`
3. Generate a new key pair on the `dokku` server `ssh-keygen -q -t rsa -b 2048 -f "/var/lib/dokku/data/storage/hq/.ssh/notes_id_rsa" -N ""`
4. Store the public key in the GitHub repo (Settings -> Deploy Keys)
5. Generate GitHub known hosts `sudo bash -c "ssh-keyscan -t rsa github.com >> /var/lib/dokku/data/storage/hq/.ssh/known_hosts"`
7. Create data directory to persist indices between deploys `mkdir /var/lib/dokku/data/storage/hq/data && dokku storage:mount hq /var/lib/dokku/data/storage/hq:/root/data`
8. Create skills directory `mkdir /var/lib/dokku/data/storage/hq/data/skills`
9. Create workspace directory for sandboxed tools `mkdir /var/lib/dokku/data/storage/hq/data/workspace`
10. Generate a VAPID key pair, private key with `openssl ecparam -genkey -name prime256v1 -out private_key.pem`, and public key with `openssl ec -in private_key.pem -pubout -outform DER|tail -c 65|base64|tr '/+' '_-'|tr -d '\n'` (remove the trailing `=` in the public key and hard code it into `index.js`)
11. Add the following environment variables using `dokku config:set hq {ENV_VAR}`:
- `HQ_NOTES_REPO_URL` to the GitHub repo with notes
- `HQ_NOTES_DEPLOY_KEY_PATH` to `/root/.ssh`
- `HQ_STORAGE_PATH` to allow indices to persist between deploys
- `HQ_VAPID_KEY_PATH` for push notifications
- `HQ_NOTE_SEARCH_API_URL` for the note search AI tool
- `HQ_GMAIL_CLIENT_ID` and `HQ_GMAIL_CLIENT_SECRET` for Google OAuth (calendar and the Gmail MCP OAuth flow)
- `HQ_GMAIL_MCP_CLIENT_ID` and `HQ_GMAIL_MCP_CLIENT_SECRET` to override the Gmail MCP OAuth client (optional)
- `HQ_GMAIL_MCP_URL` to override the Gmail MCP server endpoint (optional)
- `HQ_GMAIL_MCP_REDIRECT_URI` to override the Gmail MCP OAuth callback URL (optional;
  defaults to `{HQ_NOTE_SEARCH_API_URL}/oauth/gmail/callback`)
- `HQ_GOOGLE_SEARCH_API_KEY` and `HQ_GOOGLE_SEARCH_CX_ID` for the Google search API
- `HQ_LOCAL_LLM_HOST` for the OpenAI API hostname (defaults to "https://api.openai.com" if not set)
- `HQ_CALENDAR_EMAIL` to us for meeting prep
- `HQ_LOCAL_LLM_MODEL` for the OpenAI model to use (defaults to "gpt-4.1-mini" if not set)
- `HQ_LOCAL_DECISION_MODEL` for the Decisions API model (defaults to `HQ_LOCAL_LLM_MODEL` if not set)
- `HQ_SYSTEM_MESSAGE` to customize the base system message for chat sessions
- `OPENAI_API_KEY` for OpenAI API authentication (ignored when using a local LLM server)
- `DOKKU_DOCKERFILE_START_CMD` to `serve --host 0.0.0.0 --port 2222`
12. On local, add remote `git remote add dokku dokku@<dokku-host>:hq`
13. Build and deploy locally (avoids Rust compilation on the Dokku server): `./bin/build-deploy.sh`
    The container runs `hq migrate` before starting the server, so schema changes ship with each deploy.
14. Increase the default proxy timeout `dokku nginx:set hq proxy-read-timeout 5m` and max body size `dokku nginx:set lm-proxy client-max-body-size 10m`
15. Redeploy the app so the `nginx` changes take effect `dokku deploy hq`

## Queries

Searching the index uses AQL (Alex Query Language) which is roughly `orgql` syntax with some customization.

| **Type**        | **Example**                | **Notes**                                              |
|-----------------|----------------------------|--------------------------------------------------------|
| Fielded Term    | `title:rust`               | Single term                                            |
| Phrase          | `title:"rust programming"` | Quoted term                                            |
| Multiple Values | `tags:work,urgent`         | Comma-separated values are OR-ed together              |
| Repeated Field  | `tags:work tags:urgent`    | Repeating a field is AND-ed                            |
| Default Term    | `hello world`              | Searches the title and body fields                     |
| Negation        | `-title:rust`              | Prefixing a term with `-` negates it                   |
| Field Exists    | `deadline:`                | Matches documents that have a value in the field       |
| Range           | `date:>2025-01-01`         | Operations supported `>`, `>=`, `<`, `<=` on date fields |

There are no explicit `AND` / `OR` / `NOT` keywords. Terms separated by
spaces are AND-ed; values separated by commas are OR-ed; prefix a term with
`-` to negate it. Comma OR works only within one field — for OR across
different fields, run separate searches. To search for the literal word
`AND`, `OR`, or `NOT`, quote it (`"AND"`).

### Fields

`title`, `body`, `tags` (alias `tag`), `status` (alias `todo`), `category`
(alias `project`), `type` (`note`, `task`, `meeting`, `heading`, `chat`),
`date`, `scheduled`, `deadline` (alias `due`), `closed`, `file_name`, `id`,
`chat_role`.

Task statuses are `todo`, `next`, `waiting`, `done`, `canceled`, and
`someday`.

Queries are validated before they run: unknown fields, invalid `type`
values, ranges on non-date fields, and malformed `YYYY-MM-DD` dates produce
an error explaining what was expected. The AI `search` tool uses the same
validation and returns those messages to the model so it can correct the
query.
