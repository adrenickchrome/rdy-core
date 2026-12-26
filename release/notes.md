**Your intent, ready for anyone who needs it.** rdy stores what you intend and decided, and gives it to whoever needs it in a form they can use: a docs site for people, briefings and instructions for agents. Before an agent writes, rdy shows it what governs the change and what depends on it. After the write, rdy shows what the change affected. Nothing joins the accepted design until a person approves it.

rdy 0.74.0 adds agent profiles. A rule for one kind of agent, such as a reviewer, arrives in full when the agent states that profile. `rdy_rule` can save such a rule in one call. The tool schemas now list `kungfu`. The store and dump formats and the store features do not change, so you do not need to dump and load. Restart running daemons after you upgrade: see Changes. This release keeps the compatibility promise of Release 1. See "About Release 1" below.

## What you get

- **Docs and decisions as one project.** Write docs, requirements, terms and decisions as linked blocks, not loose files.
- **Agents work through MCP.** Claude Code, or any MCP client, reads and writes through rdy's tools, over stdio or a local HTTP endpoint. Each agent gets a briefing before it edits. An MCP read gives 1,000 tokens when a call names no `max_tokens`, and `rdy_session` hands back the project overview.
- **Edit a whole doc as Markdown.** An agent reads a doc as Markdown, edits it, and sends the whole text back. rdy works out the block changes by anchor.
- **Instructions for agents.** rdy's own agent guide is built in. Keep your rules in rdy too, each with its reason. Every agent gets the rules it needs at the start of a task, and your own rules follow you to every project.
- **Warnings when work skips rdy.** Optional hooks warn when a commit changes decided code and cites no decision, or when an agent edits rdy's files directly. They never block.
- **Proposals and approvals.** Agent work lands in a view. You see the impact, then approve it or not.
- **Docs that match the release.** Record which release ships each decision. A public site then shows only what has shipped, and a release check catches content that is ahead of the build.
- **Find similar content.** Rank search hits by relevance, or find the blocks most like a block or a draft text. rdy scores the words and links that blocks share, with no model.
- **Ask for rows.** `rdy_query` and `rdy q` take a query: a filter, then stages such as `follow`, `select`, `count by`, `sort` and `limit`. You get rows, in a fixed order, with a cap on cost.
- **It catches drift.** When a decision changes, rdy marks every page that rests on it. It also flags a page that states a different number for a recorded value.
- **Linked projects.** Cite the decisions and instructions that another project delivers through rdyhub. Your project keeps the version it cites until a person adopts a newer one.
- **Bring your Markdown.** Import a folder of Markdown files as docs. A preview shows what maps, and what does not, before anything is written.
- **Share through a hub.** Push canon and views to a hub repo, pull them back, and clone a project from its hub URL. A clone opens at the canon tip and fetches the older history after it. Fork a project at one of its tags, and port landed changes from another project into a view.
- **Checks that you write.** A pack rule can test each block with a WebAssembly module, in a sandbox with fixed limits.
- **A live docs site.** `rdy site` gives you a local site that refreshes as changes land.
- **A README from your docs.** Export one doc as one Markdown file, with its images in a folder beside it.
- **Local and private.** Everything runs on your machine: no account, no hosted service, no model inside rdy. Only a push, pull or clone that you run talks to a hub.

## Install

To install from the archive instead:

**macOS (Apple silicon):**

```sh
curl -LO https://github.com/adrenickchrome/rdy-core/releases/download/v0.74.0/rdy-0.74.0-aarch64-apple-darwin.tar.gz
tar -xzf rdy-0.74.0-aarch64-apple-darwin.tar.gz
mkdir -p ~/.local/bin && mv rdy-0.74.0-aarch64-apple-darwin/rdy ~/.local/bin/
```

**Linux (x86_64):**

```sh
curl -LO https://github.com/adrenickchrome/rdy-core/releases/download/v0.74.0/rdy-0.74.0-x86_64-unknown-linux-gnu.tar.gz
tar -xzf rdy-0.74.0-x86_64-unknown-linux-gnu.tar.gz
mkdir -p ~/.local/bin && mv rdy-0.74.0-x86_64-unknown-linux-gnu/rdy ~/.local/bin/
```

**Windows (x86_64), in PowerShell:**

```powershell
Invoke-WebRequest -OutFile rdy-0.74.0-x86_64-pc-windows-msvc.tar.gz https://github.com/adrenickchrome/rdy-core/releases/download/v0.74.0/rdy-0.74.0-x86_64-pc-windows-msvc.tar.gz
tar.exe -xzf rdy-0.74.0-x86_64-pc-windows-msvc.tar.gz
New-Item -ItemType Directory -Force "$HOME\.local\bin" | Out-Null
Move-Item -Force rdy-0.74.0-x86_64-pc-windows-msvc\rdy.exe "$HOME\.local\bin\"
```

On macOS and Linux, if `~/.local/bin` is not on your PATH, add `export PATH="$HOME/.local/bin:$PATH"` to your shell profile. On Windows, add `$HOME\.local\bin` to your PATH. Then check:

```sh
rdy --version
```

It prints `rdy 0.74.0`.

On macOS, if you downloaded the archive in a browser instead of with curl, macOS may block the binary. Run `xattr -d com.apple.quarantine ~/.local/bin/rdy` once.

**macOS (Apple silicon) and Linux (x86_64):**

```sh
curl -fsSL https://getrdy.dev/install.sh | sh
```

**Windows 11 (x64), in PowerShell:**

```powershell
irm https://getrdy.dev/install.ps1 | iex
```

Each installer checks the release signature and the archive's SHA-256 before it installs. It puts `rdy` in `~/.local/bin` for your user, and asks before it changes your PATH.

## Release key

This release is signed by rdy's machine release key, the same key that signed 0.46.0, 0.47.0, 0.48.0, 0.49.0, 0.50.0, 0.51.0, 0.52.0, 0.53.0, 0.54.0, 0.55.0, 0.56.0, 0.57.0, 0.60.0, 0.61.0, 0.62.0, 0.63.0, 0.64.0, 0.65.0, 0.66.0, 0.67.0, 0.68.0, 0.69.0, 0.70.0, 0.71.0, 0.72.0 and 0.73.0. To check the signature of your download, follow "Verify the download" in the README. The allowed-signers line for v0.74.0:

```text
rdy-release namespaces="rdy-release-v1" ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIUyk+U70yjuD/Ixg86ti9BBo0Kc/NL0ps3KAOAIVC/8
```

Fingerprint: `SHA256:Tj8hfra0U07asaeSZkt1b5e1HGJ+w8vMzLrn+G6/+/M`.

Compare this line and fingerprint with the ones in the README at v0.74.0. Use the key only when both match.

## Try it: your first project

1. **Make a project.**

   ```sh
   rdy init ~/my-project && cd ~/my-project
   ```

2. **Set up rdy for your agents.** In the project folder, run:

   ```sh
   rdy setup
   ```

   It creates your own rules project, the meta project, if you have none. It also adds three lines at the top of `CLAUDE.md` and `AGENTS.md` that tell the agent to call `rdy_session`, then `rdy_instructions`, at the start of each task. That call gives the agent rdy's guide, so you download nothing.

3. **Connect your agent.** Run `rdy setup` before you connect the agent. Then connect it and start its reader or writer session. For Claude Code:

   ```sh
   claude mcp add rdy -- rdy mcp --project "$PWD"
   ```

   For another MCP client, add this server to its config (write the full path; most clients do not expand `~`):

   ```json
   { "mcpServers": { "rdy": { "command": "rdy", "args": ["mcp", "--project", "/home/you/my-project"] } } }
   ```

   If the client does not find `rdy`, give its full path as `command`, such as `/home/you/.local/bin/rdy`. On Windows, give the native path, such as `C:\Users\ana\my-project`, and write each backslash twice in JSON.

   A session lasts as long as one `rdy mcp` process, and keeps one actor and one run. To start another run, start a new `rdy mcp` process. On the same process, a second `rdy_session` with another actor or run gets `E_BAD_INPUT`. A client that starts a new process for each call must start a new session each time.

   The agent starts its session with `rdy_session`. The call takes `actor`, its own `agent:` actor such as `agent:claude`, `run`, a name for the work, and `role`, `reader` or `writer` (default `writer`). The reply also holds the project overview. rdy's guide tells it to. Approving stays with you: an agent cannot start an approver session over MCP.

4. **Ask your agent for something real.** For example:

   > Start an rdy session in your own view, then read its overview. Help me design retention for an AI support assistant. Our intent is to keep only the customer data we need, for as short a time as we can, and be able to explain the choices. Start with a decision to delete raw conversations after 30 days and keep anonymised metrics for 2 years. Create the storage docs and link them to the decision. Propose the first design for my approval.

   The agent first loads its rules with `rdy_instructions`. Each ruleset has its own `kungfu` value and names the tools it covers. The agent passes each tool the value of the ruleset that covers it. On a later `rdy_instructions` call, it passes `kungfu` as a list of every value that it holds, the bootstrap's included. A call without the value, or with an old one, still runs, with the warning `W_KUNGFU`. A write to content whose `lifecycle` is `stable` must cite a brief token, in the write's `brief`. A write to draft content needs none, so the first writes in a new project need no brief. `rdy_brief` takes block ids or a path, and gives its token in `base.token`. For a write, pass the briefing token as `brief` beside `ops`. A brief reply holds it in `base.token`; an `E_BRIEF_REQUIRED` reply holds it in `briefing.base.token`. A list of decision ids is not a briefing token. Without ids or a path, `rdy_brief` refuses with `E_BAD_INPUT`. When `rdy_decide` or `rdy_write` creates blocks, its result also gives a token for those blocks, in `briefing.token`. An agent that wants more of a read passes `max_tokens`. An MCP read gives 1,000 tokens when it names none.

   A doc type can ask for sections: a doc with `doc_type: overview` needs Summary and Goals. Create the doc and its required sections in one write. If you split them, expect `W_SKELETON_MISSING` until the sections exist. It is a warning, not a refusal.

   A write is `rdy_write {ops: [...]}`. Each op gives `op`, such as `create` or `update`, with the block's `type`, `id`, `parent`, `fields`, `body` and `links`. This example uses four block types: `folder`, `doc`, `section` and `prose`. A section's `title` goes in `fields`, and its parent is the doc. `implements` is not a link: it is a field of the write, next to `ops`, and names the decisions that the whole write carries out. A doc's `title` and `doc_type` go in `fields`. A link reads `"links": {"decided_by": [{"target": "D-<id>"}]}`.

   A doc holds no text of its own: its opening paragraph is a prose block inside it. So a doc takes no `description`, and a folder takes one in `fields`. To link a doc to the decision, the agent puts `decided_by` on a block inside the doc. A folder and a doc in it can go in one `rdy_write`: the agent gives the new folder an `id` that starts with `$`, such as `$storage`, and uses that name as the doc's `parent`. The agent records a decision with `rdy_decide`, which takes the decision's text as `statement`. It also gives the decision's card a `title` of 80 characters or fewer and a `why` of 160 or fewer. Without them, the reply warns `W_CARD_WORDS`. To propose, the agent calls `rdy_propose {title, summary}`, both in plain words. rdy refuses a call without `title` with `E_BAD_INPUT`. A proposal with no summary gets no card.

5. **Review and approve it yourself.**

   ```sh
   rdy pending
   ```

   This shows what waits for you, with the impact of each proposal. Approve with `rdy approve P-<id>`, or tell your agent your answer. Without `@<n>`, `rdy approve` takes the proposal's latest version, which the card shows as `P-<id>@<n>`. If you answer a card in chat with Later, it stays hidden until the chat session changes, and `rdy pending` counts it as snoozed. When a proposal adds a decision, its option reads "Approve P-\<id\> and confirm D-\<id\>": approving it also confirms the decision.

6. **Read the result.**

   ```sh
   rdy site
   ```

   Open the link. The home page links to the folders, and each folder's page links to its docs. Each page's address ends in `.html`. An agent reads the same docs with `rdy_read`, with no browser. Now ask your agent: “For EU customers, raw conversations must be deleted after 7 days. Keep the 30-day rule elsewhere and the 2-year metrics window.” The agent briefs on the decision and its connected docs, follows the consequences, and brings you the proposal to approve.

   A decision gets a card of its own only in some cases. For example, it supersedes or revokes a live decision, it is `one_way`, or no content applies it yet. If the agent refines the first decision and applies the new one in the docs, you get one card. `rdy_decide` takes the decisions that a new one refines as a list, in `refines`. Before it proposes, the agent answers each open item of the change plan with `rdy_plan {answers: [{item, act, reason}]}`. A `confirm` item takes `act: "confirm"`. An update of the block does not close the item. The answer closes it. The agent first updates the blocks whose text the new decision changes. Then it answers each `confirm` item, also for a block that it did not change.

   If `rdy pending` shows more than one card, answer each one, or tell your agent your answers. `rdy approve` names any card that it waits for.

   To port landed work from another local project or its dump, run `rdy view replay <target-view> --from <project-or-dump> --brief <target-brief-token> <source-change-or-landing>`. In chat use `rdy_view` with op `replay`, `view`, `from_file` naming the source dump, `brief` and `changes`. Read the result's conflicts and consequences before proposing.

   New content shows a **Planned** label. A new decision starts planned, so the content that cites it does too. Set `built` on the decision when the work ships.

   On a remote machine, the link is on `127.0.0.1`. Open an SSH tunnel to the port in the link first, for example `ssh -L <port>:127.0.0.1:<port> <host>`.

   The site keeps running after `rdy site` exits. To stop it, close your agent's session first: quit the agent, or end the `rdy mcp` process that your client started. `rdy mcp` ends when its standard input closes. Then run `rdy serve --stop` in the project folder. An `rdy mcp` that is still open logs `E_DAEMON_GONE`. `rdy serve --stop` prints `stopped`, or `no daemon running` when none was running. Your meta project has its own daemon, which starts at the agent's first `rdy_instructions` call. Stop it with `rdy serve --stop --project <path>`. Use the path that `rdy setup` printed when it created the project. By default, the path is `.rdy/meta` in your home folder, such as `~/.rdy/meta`.

## What changed since 0.73.0

### New features

- **Agent profiles.** Some rules are for one kind of agent, such as a reviewer. Put such a rule in a ruleset that is not required, with the selector `profile:<name>`. An agent states its profiles with `profile` on `rdy_session`, or with `rdy/profile` in `_meta`. `rdy/profile` holds for that call only, so send it on the `rdy_instructions` call. At the CLI, pass `rdy instructions --profile <name>`.
- **What arrives.** `rdy_instructions` delivers each project or person ruleset with a matching selector in full, with the required rules. All rules of that ruleset arrive. The menu's `hints` show the profile names.
- **Names.** A name has 1 to 64 letters, digits, `-`, `_` or `.`, with a letter or digit at each end. It cannot be `none`, `work`, `canon` or `inflight`, or start with `reaffirm-` or `adopt-`. A session states at most 16 names.
- **How long a saved list lasts.** rdy drops it after one hour with no MCP call from that actor and run. A daemon exit or restart drops it too. The agent sees no refusal and no warning, and its next `rdy_instructions` holds no profile rules. State the profiles again with `rdy_session`, then call `rdy_instructions`.
- **What a profile does not do.** It grants no permission. It does not deliver organization, team or cited rulesets. It covers no edit and no command, so it gives no coverage warning.

For example, say to your agent: "Write a rule for reviewers: run the tests before you give a verdict." The agent saves it with one call:

```text
rdy_rule {"scope": "project", "op": "add", "ruleset": "Reviewer", "applies_to": ["profile:reviewer"],
          "text": "Run the tests before you give a verdict.",
          "why": "A verdict rests on a test run.",
          "evidence": "Write a rule for reviewers: run the tests before you give a verdict."}
```

A review agent then calls `rdy_session` with `profile: ["reviewer"]`, and then `rdy_instructions`. The reply holds the `Reviewer` ruleset in full.

- **`rdy_rule` creates a named ruleset.** On `op: "add"`, a `ruleset` name that does not exist creates that ruleset, not required, with the rule. The scope's default name, "My rules" or "Project rules", creates the required default instead. Before, rdy refused with `E_NOT_FOUND`. Check the name, because a typo makes a second ruleset. With no `applies_to`, the rule reaches every task. The reply's `rule.ruleset_required` says whether the ruleset is required. A name that is the key or path of a doc still finds that doc. An unknown id or nested path is still `E_NOT_FOUND`, and so is an unknown ruleset on `edit`.

### Changes

- **Upgrade to 0.74.0.** You need no step of your own for the store. Store format 19, dump format 4 and the store features stay as in rdy 0.73.0. You do not need to dump and load. rdy 0.74.0 opens a 0.73.0 store as it is, and loads every earlier dump, except one with the first-use fault below. The agent guide's text changes, so the rulesets whose text changed get new kungfu values. After the upgrade, each agent calls `rdy_instructions` again for its current values.
- **Restart running daemons after the upgrade, the meta project's too.** Run `rdy serve --stop` in each project. For the meta project, run `rdy serve --stop --project <meta path>`.
- **From 0.72.0.** After a pull that met a choice between alternatives, use only rdy 0.73.0 or later on that project folder. A hub that checks landings with rdy 0.72.0 or older can refuse a landing that your pull replayed.

- **Update rdy on every machine that works in the project before a required ruleset gets a profile rule.** What an older rdy that reads the project does depends on the ruleset. With the rule in a ruleset that is not required, `rdy instructions` leaves the rule out and gives no warning. With the rule in a required ruleset, `rdy instructions` fails with `E_VALIDATION` and the words "invalid selector profile:". It then gives no rules at all. Update that rdy to 0.74.0. Put a profile rule in a named ruleset. With no `ruleset`, a profile rule goes into the default ruleset. That one is required, so the rule reaches every agent, with no warning. Do not send `rdy/profile`, or `profile` on `rdy_session`, to an older rdy, because it refuses the call with `E_BAD_INPUT`.

- **The tool schemas list `kungfu`.** A client that checks arguments against the schema refused the call that rdy's own rules show. Now each tool that a ruleset value covers lists `kungfu` as an optional string. `rdy_instructions` lists it as an optional list, and `rdy_session` lists none. A missing or wrong value still never stops a call.

- **For programs that embed rdy.** `RdyError` gains the field `upstream_code`, and `RuleInfo` gains `ruleset_required`. In `rdy-mcp`, `SessionParams`, `Claim`, `Asked::Options` and `Settings` gain `profile`. A program that builds or matches one of these in full must add the field.

### Fixes

- **rdy shows the hub's words for a code that it does not know.** Before, rdy said only that the hub refused the request. Now `rdy publish`, `rdy push`, `rdy pull` and a clone by URL give `E_UPSTREAM_REFUSED` with `the hub refused the request with <code>: <the hub's message>`, and the hub's fix. Sign-in and the key commands do not change.

- **The held-push warning names the hub's code.** A pull can fail to read the outcome of a held push. When the hub's code is one that rdy does not know, `W_UPSTREAM_HELD_LOOKUP` now shows that code, not `E_UPSTREAM_REFUSED`.

- **A parked landing proposes its decisions again.** A pull can set a landing that accepted a decision aside in a `pull-<n>` view. The view now holds your changes without rdy's acceptance change. Each decision that the landing accepted is proposed again, and the approve card lists it, with each decision that it replaced. Its landing gives a new decided date. A later parked change to a block that the acceptance wrote becomes a conflict that you resolve. For an edit of the accepted decision itself, exclude the edit, land the view, then write the edit again. Before, a pull also failed as a whole for a parked block under a parent in conflict. Now that block goes into the view. A view that an older rdy parked does not change.

- **A new clone completes after a replayed landing.** A pull can replay your landing, and a push then sends it. After that, `rdy clone` with rdy up to 0.73.0 never completed the history of the new clone. `rdy pull` and `rdy fsck` failed in it with `E_IO` and the words "as the landing of change". The hub and older clones were never damaged. For a stuck clone, update rdy first, then run `rdy reindex`, then `rdy pull`. `rdy pull` alone fails, and rdy does not repair the clone by itself. A new clone with rdy 0.74.0 also works.

- **An edit after a replay names the replayed change.** After a pull replayed your landing, or after a `rdy_view` replay whose view landed, your next edit of the same block could depend on the change from before the replay. A hub can refuse a landing with such a change, or fail to render the project. A change that already holds the wrong dependency keeps it.

- **A dump taken during a first use loads.** A dump taken while another write used a store feature for the first time could not be loaded. The load refused it with `E_DUMP`, `dump metadata does not match its header`. Such a file from an older rdy is still refused: take a new dump. The dump format stays 4.

### Project and build

- **A new contract.** The folder `crates/rdy-qa/fixtures/contracts/` gains `rdy-0740-v1.json`.
- **Release builds run beside the gate.** The release builds and the install checkers have a workflow of their own, which starts with the gate.
- **Tests.** Changes to the tests do not change how rdy behaves.

## Feedback

This is early. Tell us what worked and what did not: https://github.com/adrenickchrome/rdy-core/issues

**Known issues in this release:**

- A dispute, or a dispute resolution, made after a removal request still makes the request stale. Make the removal request again.
- A ruleset's "when" text can show two paragraphs when the first block of the ruleset holds two.
- When the project and your meta project each hold close to 5,000 rulesets, the menu can pass its 5,000-entry limit.
- When rdy cannot read the folder of your meta project, it treats the meta project as missing. Your own rules are then left out with no error.
- A validation error from your meta project loses its list of issues.
- On Windows, `rdy setup` can overwrite a change that another tool saves to `CLAUDE.md` or `AGENTS.md` while it runs. Run it when no other tool is saving those files. A macOS or Linux file system with no atomic swap keeps a short window too.
- A malformed `load` value is refused with a different message from the documented one.
- `instructions.person` set outside the user config warns only on the CLI's standard error, not in the tool reply or the CLI's JSON.
- The CLI's plain-text briefing shows neither the as-built status nor `W_AS_BUILT_OVERRIDE`. `rdy show` and the MCP tools show both.
- A review page does not show the Planned or since label on removed content.
- A confirm can silence `W_AS_BUILT_OVERRIDE` even when another as-built item of the same proposal was updated, not confirmed.
- When a decision's `built` changes and then changes back, an earlier confirm silences `W_AS_BUILT_OVERRIDE` again.
- `rdy publication check --against` can miss what a shown section reveals when a planned decision outside the selection becomes built.
- In a project with very many keys in one doc, a key change can land without a new assessment.
- A rule that you remove twice and then state a third time, with the same text, selectors, ruleset and reason, stops as not ready. Give it a different reason.
- The tool schemas show example ids, such as `D-W2HXR`, `FW-E3` and `M2c3`, that look like real ids. They are only examples. Earlier releases showed them too.
- On Windows, the checksum step of the install guide, `Get-FileHash`, fails with "not recognized" when another program starts Windows PowerShell 5.1 from PowerShell 7. Run the step in a normal PowerShell 5.1 or 7 window.
- With a size limit on a publication, a render can hold up to the number of render threads plus 2 pages. Each page can be up to the room that is left. The render never passes the limit.
- A render's search entries for a page can pass the size limit of the search index in memory before rdy refuses the index.
- When a render passes two different limits, it reports only the first one, in page order. Fix that limit, then render again to see the next.
- On a hub whose project has a removal, a pull cursor does not make the walk of the records that the client holds shorter. The batch is still complete.
- An upgrade from an older store format can still be slow for a landing that copies very many large blocks in one change.
- Opening a store can refuse, not cut, a torn batch when a complete later batch follows it whose records hold only zero bytes.
- A power loss can come after a load, a clone, a follower's first fill or an init, before the system writes the emptied first-batch record to disk. Then the old record can stay beside the new store. The first batch can then log other tension moves than a full build. After such a power loss, delete `.rdy/run/transition-baseline.json`.
- A load, a clone or a pull still adds the records that it receives to the log one at a time. On a Mac where other programs flush to disk, a large load can be slow.
- Your meta project has its own daemon. `rdy serve --stop` in a project does not stop it.
- A daemon that serves for a long time still keeps a little more memory with each landing after its caches fill. On the bench machine, its live memory grew by about 33 KB for each landing from landing 200 to 400. We have not found every cause yet.
- A misspelt or unknown kind under a pack's `tensions_across` is ignored with no warning. The docs say it warns with `W_CONFIG_UNKNOWN`.
- A publish that is already running fails with `E_UPSTREAM_AUTH` when another sign-in for the same install becomes due. Run `rdy auth state`, then publish again.
- In a single-file export, a doc whose title holds two spaces in a row, such as `A  B`, gets a link to itself that misses. The heading is `# A B`, but the link is `#a--b`.
- In a multiline field that is not a prose body, fenced code in a list item is also read as code. A ref in that code stays as typed, is not checked and adds no link. The rule is for prose bodies only.
- In a project of about 50,000 blocks, writes became slower after rdy 0.46. On the bench machine at rdy 0.67.0, a write takes about 0.84 ms, where it took 0.36 ms in rdy 0.3.0, and about 1.5 ms when it returns consequences.
- After a landing, an open review page waits until the daemon has rendered all the open pages again. With many review pages open, this can take several seconds.
- Live site and review pages:
  - With many review targets in the site's memory, rdy can drop its build of canon or a tag to make room. The next request for that page then builds it again once.
  - The history that a review through a profile keeps is not counted in the site's memory cap. When rdy drops such a target while one of its pages is open, the history stays.
  - rdy counts some parts that review targets share more than once, so it can drop a review page before it must.
  - Each review page that is not yet rendered builds the navigation again, so the first view of a page costs more time than it needs. The times above include this.
  - The first view of a text page in a review through a profile reads the target's selected image files first.
  - In a review through a profile, an image with no dark version can count as two files. A target at exactly 32,000 files can then be refused with `E_LIMIT`.
- Suspects:
  - A suspect on a superseded decision suggests "update <block>, or repin it to <decision>". A repin does not clear such a suspect: update the block, or point it at the decision that supersedes it.
  - A suspect whose premise was superseded reads only `superseded`. It names neither the decision that supersedes it nor what changed.
  - `rdy_trace` can show no premises for a decision that has a `depends_on` link.
  - `rdy_view create` with a bare landing hash as `base` gives a fix about forking a view. Write the base as `landing:<hash>`.
- A content removal keeps the upgrade backup that a pending upgrade completion names, so that backup can still hold the removed text until the completion ends. Only a removal that finishes at an open after a crash can meet this.
- Sync with a hub:
  - A stopped publish's push id has no age. The next publish of the same tag resumes under it, also after the hub's quarantine for that upload has ended.
  - A pull with replay walks the project's retained history for each operation, also when nothing is left to replay. Its time and memory grow with that history.
  - A forced push, a restore and a take of hub canon read the state again after you confirm the card. If canon moves between the card and the run, the move can remove landings that the card did not name.
  - A push of a fork alone treats its source project as absent from the hub, also when the hub has it.
  - After local history moves on, a push that resumes an upload can send a different batch from its first try, and the hub can refuse it.
  - A restore can use a held hub tip as its history base when that tip descends from the dump's canon. The hub then refuses the restore.
  - `rdy clone <url>` with no target folder, run in an empty current folder, replaces that folder. Give a target folder.
  - When the project description that a push sent holds a newline or a tab, `rdy clone <url>` of that hub repo fails with `E_BAD_INPUT`. A new push does not fix it.
  - A clone refuses a hub pack whose custom parent pack this rdy does not have, with `E_BAD_INPUT`.
  - When the last flush of the folder fails after the clone is in place, the clone returns `E_IO` but leaves the project there.
  - A pull reply does not list the warnings about removals that a publication does not cover. `rdy status` and `rdy_overview` show them in `uncovered_warnings`.
  - A pull can still move a landing that a policy approved to a `pull-<n>` view. Propose that view and have a person approve it.
  - With a hub that sends no code, message and fix for each entry, an ambiguous landing request can still read as `E_UPSTREAM_UNCERTAIN`. If a second push gives the same error, look on the hub for more than one open landing request that matches your push.
  - A hub that checks landings with its own rdy can refuse a landed `pull-<n>` view that holds a decision that an older rdy parked. The same holds for an acceptance change that you replayed by hand into a view that a pull then parks.
- Forks at a tag:
  - When the last sync of the folder fails after a fork is in place, the fork returns `E_IO` but leaves a complete project there. A retry then gives `E_ALREADY_EXISTS`. Check the project with `rdy fsck`, or remove the folder and fork again.
  - In a fork, a search in the scope of a proposal, by its full hash, can read a correction made after the tag.
  - On Windows, a file or folder that another program makes at a clone or fork destination, while rdy moves the new project into place, can be replaced.
- A clone by URL with the history to come:
  - `rdy status` in text form does not print the notes of the byte report. `rdy status --json` gives them.
  - The `rdy_clone` tool description does not yet say that a clone can be ready before its history.
  - After a clone by URL is ready, its history takes longer to complete than a clone of the whole history: about 24 s, where a whole-history clone took 13.3 s, on the test project above. rdy checks the history more than once after the fetch.
  - While the history is incomplete, its completion reads the held records before its size limits apply, so a very large project can use much memory there.
- Disk space:
  - Each compact counts the mapped spans that cannot punch holes again, so the count in its note can include spans from earlier passes.
  - When the file system cannot punch holes, the pass that runs after a write records no note. The next `rdy compact` reports it.
  - Your own writes made before a pull or a clone into the project wait for `rdy compact` too. The pass after a later write does not count them.
  - `rdy fsck` accepts a `Received` row in the span map that points past the end of the log. Only store files that do not match can make one.
  - In rdy-adapter, a hub move with no removals writes no `Received` row, so the next write on that holder maps the moved history.
- Hub downloads and large replies:
  - A dump download refuses a reply with any `Content-Encoding` other than identity.
  - A get that a hub refuses for its size, with no `args.get_batch_bytes` in the refusal, ends the clone or pull with the hub's error.
- Search:
  - In a `like` or `like_text` search, `ignore_case` has no effect. `like` takes a block id, not a key or a path.
  - An edit can change which lines a `like` hit shows, and the page cursor then goes stale with `E_PAGE_STALE`. Search again from the first page.
- Ports:
  - `rdy_view` replay takes a project directory as `from_file` or `from`, although it is meant to take only a dump.
  - A port that cites an unknown or stale briefing token gives `E_BRIEF_STALE` with no new briefing. Run `rdy brief` again, then retry with the new token.
  - A project can hold canon landings, taken from a hub, with foreign pins that it holds no delivery for, while its own land of the same content is refused.
- Hub reads in rdy-adapter:
  - A pushed view whose included change was redacted does not render at an op. The holder and the render process refuse it. A read of the same scope works.
  - `rebase_test` and `replay_test` read deletions as of `onto`. A block that was deleted before `onto`, and that the chain re-creates, deletes and re-creates again, can show a false `deleted_since`. A real pull of the same chain is clean.
  - On a chain where one landing deletes a block and a later landing re-creates its id, a real pull stops at the same landing as the replay test. The cause of the real stop can be the gate or a conflict. The replay test always says `conflict`.
  - The replay test's check of each landing reports `assessment_matches` for the stored assessment of the source landing, not for the new assessment of the replayed landing.
- Check modules:
  - Fuel counts come from wasmi 2.0.2's default operator costs. A later wasmi can change them, so a module near a fuel limit can pass in one release of rdy and fail in the next.
  - A module rule's reach can be slow when a written block has very many referencers. In a debug build, a block with 100,000 referencers did not finish in 7 minutes.
  - Two proposals that each add one block to a module rule's selection can both land on their old assessments. A later scan of the whole selection can then fail on the rule's fuel.
  - The verdict cache counts key and text bytes, not heap bytes. In one measurement, a full cache held about 474 MiB of heap.
  - The example module's JSON reader stops at the judged block's closing brace, and accepts some text that is not valid JSON. rdy always sends valid JSON, so the example reads its input right. Use a full JSON parser in your own module.
- Snapshot deltas and the daemon:
  - An upgrade that rdy refuses, for example on a snapshot whose bytes are not canonical, keeps its backup. Every later open to write then refuses with `E_UPGRADE_BACKUP`. Move the backup folder aside, then open the project again. Readers still open the project. The refusal of the upgrade gives the fix "run rdy fsck", which does not help in this case.
  - The upgrade, and the load of a dump without the feature, keep all new snapshot deltas in memory. A very long history of very large projects, such as 2,500 landings of 100,000 blocks each, can run out of memory. Nothing is written in that case.
  - `rdy fsck` accepts a snapshot delta that sets a block version that the store does not hold, when no removal took that version.
  - `rdy fsck`, dump and load accept snapshot delta bytes that are not canonical. A take refuses them.
  - A removal report over a long history can be slow: it folds shared history again for each landing.
- Publication review:
  - A first check's `included.rows` give no `path`, `digest` or `redacted`, although an added doc row gives them.
  - Excerpts of decisions lose code backticks: "Keep `ledger` rows" reads "Keep ledger rows".
  - A decision outside the publication that a doc only records shows no title, status or excerpt.
  - When a figure with one attachment becomes prose, the review counts one update and no removed figure.
  - A diff piece that uses exactly the budget of 300 characters drops the pieces after it, with no ellipsis.
  - The text output shows `blocks: 0 added, 0 removed, 0 updated` for a doc where only decisions changed.
  - The text output prints `Some rows are omitted.` also when it cut only text inside a row.
  - After an approved removal of an attachment, the alt text of a figure outside the selection can stay in a reference row's `target_label` or `source_label`.
- Repo links. All but the first of these need deliveries from rdyhub:
  - Two views that each add a repo link with the same alias, for different repos, can both land. Reads then use the link with the lower block id.
  - A misspelt link kind on a cited target, such as `decided_byy`, is accepted with no warning.
  - A new project refuses a whole delivery with `E_UNRESOLVED_REF` when the delivery holds a version that was already redacted.
  - When two links deliver the same version, a removal proof taken through one link also erases the other link's copy. `rdy fsck` then fails for the other link.
  - With two links to one project, adopting a new version of its instructions through one link also moves the other link's baseline.
  - An adopted instruction set takes its ruleset doc and its `required` flag from the latest delivery, but its rule text from the adopted version.
  - After a link is changed to another repo, a delivery equal to the last one is taken as unchanged, and still names the old repo.
- MCP over HTTP:
  - A power loss soon after the first start with MCP over HTTP on can lose the token file. Saved client settings then stop working. Run `rdy mcp --http-config` again, and update the client.
- Warning hooks:
  - A real Claude Code edit on Windows is not yet proven. A real Claude Code edit on macOS, the native Windows hook tests and a real commit in PowerShell through the code hook stand in for it.
  - The code hook does not see a decision that is only proposed, in a view that has not landed. It reports the commit as checked, with no warning.
  - When the code hook must visit more than 5,000 blocks to reach a cited block's decision, it reports the commit as checked, with no warning.
  - The edit hook can warn about a doc that the working copy leaves out, when the doc's folder has a `_folder.yaml` that is not valid.
  - On Windows, when an editor saves `.claude/settings.local.json` while rdy installs or removes the edit hook, the editor's change can be lost with no `W_HOOK_CONFLICT`. Install or remove the hook when no editor is saving that file. A macOS or Linux file system with no atomic swap keeps a short window too.
  - If you change the arguments of rdy's entry in `.claude/settings.local.json` and install the edit hook again, the file gets a second `PostToolUse` entry.
  - When the `commit-msg` launcher has lost its executable bit, installing the code hook again keeps it with no warning, and Git ignores it.
  - With `rdy mcp --no-daemon`, `rdy_hook` cannot install or remove a hook. Start `rdy mcp` without `--no-daemon`.
- Instruction coverage and session values:
  - A reply near its byte limit of 16,777,216 bytes can pass it when rdy adds reload warnings.
  - The menu's size of a stored ruleset leaves out its kungfu value line, so the menu shows fewer tokens than rdy delivers.
  - The CLI checks coverage only for edits and `rdy propose`. Other commands, such as `rdy show` and `rdy review`, give no coverage warning.
  - A relayed review request does not count as a relay, so a ruleset with an `act:relay` selector gives no warning for it.
  - When more than 1,024 of a person's rulesets cover one call, rdy counts only the first 1,024.
  - Coverage reads the rulesets as they are after the action, not when the call starts. A write that adds the first rule of a ruleset warns about that ruleset. A write that removes its last rule gives no warning.
  - A daemon connection that does not give `--tools` reads `mcp.tools` again when it connects. So a change of `mcp.tools` reaches new connections before the daemon starts again.
- When a later change in the same view edits the target of a claim, the claim's pin can stay on the earlier content. The pin refresh covers only the pins of decisions.
- The corrected card in an `E_PROPOSAL_MOVED` refusal has no `base_status`. Read `rdy_pending` for it.
- A print through a profile of your session's own view that is not recorded yet is refused as "no view". A recorded view works.
- With `tensions.premise_shift` set to advisory, a valid confirm answer can get `E_PLAN_ITEM` after the pin refresh. Read the plan again, then answer.
- Queries:
  - In the text output of `rdy q` with stages, an empty list prints as nothing. A column can seem to vanish, such as `via` in a one-hop row. `rdy q --json` and `rdy_query` show the list.
  - The second example in the query guide, `path ^= reference and planned = true | follow out decided_by as d | select path id d.id d.key d.status`, gives the path and id of the decision `d`, not of the note, because a bare column reads the current block. Select `start.path` and `start.id` for the note.
  - After `select d.key`, a later `sort key` is refused with "unknown column key". A later stage names an emitted column as you wrote it in `select`.
  - The daemon and `rdy q` return up to 250,000 rows with no limit on bytes.
  - `tension` reads the open tensions at read time, also for a past scope.
  - The adapter host of rdy-adapter has no query mode.
- MCP reads and the daemon:
  - A stop or an upgrade of the daemon can wait about 30 seconds for the start lock.
  - A default MCP read can pass its budget of 1,000 tokens.
  - A page can cut a large block.
  - The default budget of the diff in `rdy_log` is now 1,000 tokens.
  - The schema of `depth` in `rdy_overview` shows a minimum of 0, but rdy refuses a depth under 1.
- The `markdown` op:
  - A doc over 100,000 tokens cannot use it, and a doc that has a section with a body cannot either.
  - There is no CLI command for it.
  - A block moved between the anchor and the end mark of another block is deleted, though its anchor is in the text. The tool text does not say so. The reply lists the delete.
  - So is a block whose anchor is damaged in a way that rdy does not refuse.
  - A supporting block that the text of another block takes in stays, and its text is also stored as content.
  - A damaged anchor of a supporting block writes a copy of its text as new prose.
  - The refusal for a changed block with removed content does not say to read the doc again.
  - In a very large edited table, over 1,000,000 cell comparisons, rows pair in order. A cell value can then be written from its shown text.
  - An insert beside blocks that share one order key, from old data, can re-key a proposed decision.
- Root lock:
  - Each process finds the lock from its own environment. Two processes with different runtime folder settings use different lock files, and neither sees the other's lock. Give every rdy process of one project the same setting.
  - A project that you rename while its daemon runs is not covered.
  - rdy 0.71.0 and older take no root lock.
  - The fix text of `E_LOCKED` for a load names `rdy serve --stop`. When someone removed or replaced `.rdy`, that command does not find the old daemon. Close the agent sessions of the project instead.
- A process that is killed during an index rebuild after an upgrade can leave the next open with no record of the acknowledged writes.
- Sessions that share one connection share an actor and run, so they share profiles and kungfu values. A second session that states another actor or run on that connection is refused with `this stdio connection is bound to another actor or run`. Use one connection for each agent.
- A claimed profile name that matches no ruleset gives no warning. When a ruleset does not arrive, check the name: names must match exactly.
- Two requests can create the same new ruleset name at the same moment. rdy refuses one with `E_VALIDATION` (`E_PATH_CLASH`), and its fix says to rename the doc. Do not rename it, because that makes a second ruleset. Close the view that the refusal names in `corrected.view`: `rdy_view` with `op: "close"`, or `rdy view close` at the CLI. `rdy_view` with `op: "list"` also shows it. Then save the rule again with a new `session_ref` (at the CLI, `--session`). While that view is open, the rule stops as not ready, and that stop leaves a second view open. Close that one too. A repeat with the same `session_ref` is refused again.
- A ruleset with no rule left is refused by its title, as "not a ruleset", and the fix says to use another name. Pass its short name instead, such as `code-reviewer` for "Code Reviewer". For the default ruleset, pass no `ruleset`, or `my-rules` or `project-rules`. After one add, the title works again.
- Two titles that shorten to the same name share one ruleset, with no sign, such as "C++ reviewer" and "C# reviewer". Check the ruleset in the reply. Give titles that differ in the letters a to z or in digits.
- A parked landing that chose between alternatives loses its "not chosen" options when the `pull-<n>` view lands. The approve card shows no `Considered options` line. The original landing keeps them.
- Another view replays your change with `rdy_view`, and that view lands. New in rdy 0.74.0: your next write of that block in the source view can then show a blocking `edit_collision`. It is false, because the other side is your own landed change, and it refuses no landing. The hint says to write the block again, but that does not clear it.
- A pull can fail as a whole with `E_DEPS_MISSING` when the parent of a parked block is not in the view, such as a doc that the hub deleted.

## Third-party source (MPL-2.0)

rdy is licensed MIT OR Apache-2.0. The binaries also contain two libraries under the [Mozilla Public License 2.0](https://www.mozilla.org/MPL/2.0/): `imbl` 7.0.2 and `imbl-sized-chunks` 0.2.0. This release attaches the exact source code of each, as its crates.io crate file. Each SHA-256 matches rdy's `Cargo.lock` at this release:

- [imbl-7.0.2.crate](https://github.com/adrenickchrome/rdy-core/releases/download/v0.74.0/imbl-7.0.2.crate) — SHA-256: `46bad832b9b463ed9398b8506488cc2e3b897a9d44f13af115f382aac71f4fec`
- [imbl-sized-chunks-0.2.0.crate](https://github.com/adrenickchrome/rdy-core/releases/download/v0.74.0/imbl-sized-chunks-0.2.0.crate) — SHA-256: `2a0813be332553f857953298749fa19549e8b61b80589757c29b4e2a804fa9c6`

Each archive's `THIRD-PARTY-NOTICES.txt` gives the license of every library in the binary.

<details>
<summary><b>About Release 1</b></summary>

Release 1 (rdy 0.47.0) is the first release of rdy with a compatibility promise.
rdy stays below 1.0 during the beta, and the promise holds anyway.

From this release on, a change that breaks a contract surface ships with its upgrade path, in the same release. The contract surfaces are:

- the store, dump, sync batch and working-copy formats, and signatures;
- the CLI's commands, arguments, flags, exit codes and `--json` output;
- the MCP tools: their names, parameters and result fields;
- the `E_*` and `W_*` codes;
- the config keys and the pack format;
- the Markdown export layouts and the site's URLs.

A renamed name keeps working, with a warning, for two minor releases and at least 30 days, whichever ends later.
Text for people, such as messages, fix texts and help, can change in any release. Match a code, never its text.
Content that the docs mark as planned is outside the promise.

Every later rdy reads every dump that this rdy writes.
If this rdy refuses the store of a project from a preview with `E_STORE_FORMAT`, move the project with dump and load.
Run `rdy dump --out <file>` with the old rdy. Then run `rdy load <file> <dir>` with this rdy, into a directory with no store.

Report problems at https://github.com/adrenickchrome/rdy-core/issues.

</details>

<details>
<summary><b>Verify the download (optional)</b></summary>

Every release is signed. `SHA256SUMS` lists the three archives and the sample project `tally.rdydump`, and `SHA256SUMS.sig` is its OpenSSH signature (namespace `rdy-release-v1`, principal `rdy-release`). rdy's machine release key signs this release.

Release signing key:

```text
rdy-release namespaces="rdy-release-v1" ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIUyk+U70yjuD/Ixg86ti9BBo0Kc/NL0ps3KAOAIVC/8
```

Fingerprint: SHA256:Tj8hfra0U07asaeSZkt1b5e1HGJ+w8vMzLrn+G6/+/M. It is the same as in the [README](https://github.com/adrenickchrome/rdy-core#release-signing-key).

| Platform | Target | Tested on |
|---|---|---|
| macOS arm64 | `aarch64-apple-darwin` | macOS 26.6.2 |
| Linux amd64 | `x86_64-unknown-linux-gnu` | Ubuntu 26.04.1 LTS |
| Windows amd64 | `x86_64-pc-windows-msvc` | Windows 11 Pro 25H2 |

To check the signature and the hash before you install, download the archive, `SHA256SUMS` and `SHA256SUMS.sig` into one folder and run:

On macOS arm64, for an archive downloaded with curl:

```sh
cd '/path/to/download' &&
'printf' '%s\n' 'rdy-release namespaces="rdy-release-v1" ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIUyk+U70yjuD/Ixg86ti9BBo0Kc/NL0ps3KAOAIVC/8' > '/path/to/download/release-allowed-signers' &&
'ssh-keygen' '-Y' 'verify' '-f' 'release-allowed-signers' '-I' 'rdy-release' '-n' 'rdy-release-v1' '-s' 'SHA256SUMS.sig' < '/path/to/download/SHA256SUMS' &&
'shasum' '-a' '256' '-c' '--ignore-missing' 'SHA256SUMS' &&
'mkdir' '/path/to/unpack' '/path/to/rdy-0.74.0' &&
'tar' '-xzf' '/path/to/download/rdy-0.74.0-aarch64-apple-darwin.tar.gz' '-C' '/path/to/unpack' &&
'mkdir' '-p' '/path/to/rdy-0.74.0/bin' &&
'install' '-m' '755' '/path/to/unpack/rdy-0.74.0-aarch64-apple-darwin/rdy' '/path/to/rdy-0.74.0/bin/rdy' &&
'/path/to/rdy-0.74.0/bin/rdy' '--version'
```

On Linux amd64:

```sh
cd '/path/to/download' &&
'printf' '%s\n' 'rdy-release namespaces="rdy-release-v1" ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIUyk+U70yjuD/Ixg86ti9BBo0Kc/NL0ps3KAOAIVC/8' > '/path/to/download/release-allowed-signers' &&
'ssh-keygen' '-Y' 'verify' '-f' 'release-allowed-signers' '-I' 'rdy-release' '-n' 'rdy-release-v1' '-s' 'SHA256SUMS.sig' < '/path/to/download/SHA256SUMS' &&
'sha256sum' '-c' '--ignore-missing' 'SHA256SUMS' &&
'mkdir' '/path/to/unpack' '/path/to/rdy-0.74.0' &&
'tar' '-xzf' '/path/to/download/rdy-0.74.0-x86_64-unknown-linux-gnu.tar.gz' '-C' '/path/to/unpack' &&
'mkdir' '-p' '/path/to/rdy-0.74.0/bin' &&
'install' '-m' '755' '/path/to/unpack/rdy-0.74.0-x86_64-unknown-linux-gnu/rdy' '/path/to/rdy-0.74.0/bin/rdy' &&
'/path/to/rdy-0.74.0/bin/rdy' '--version'
```

On Windows amd64, in PowerShell:

```powershell
& {
$ErrorActionPreference = 'Stop'
Set-Location -LiteralPath 'C:\path\to\download'
$s = [IO.File]::Open('C:\path\to\download\release-allowed-signers', [IO.FileMode]::OpenOrCreate, [IO.FileAccess]::Write, [IO.FileShare]'ReadWrite, Delete'); $s.SetLength(0); $b = [Text.Encoding]::UTF8.GetBytes('rdy-release namespaces="rdy-release-v1" ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIUyk+U70yjuD/Ixg86ti9BBo0Kc/NL0ps3KAOAIVC/8' + [char]10); $s.Write($b, 0, $b.Length); $s.Close()
& 'cmd.exe' '/d' '/c' 'ssh-keygen.exe -Y verify -f release-allowed-signers -I rdy-release -n rdy-release-v1 -s SHA256SUMS.sig < SHA256SUMS'
if ($LASTEXITCODE -ne 0) { throw 'a step failed' }
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); $n = 0; foreach ($line in [IO.File]::ReadAllLines('C:\path\to\download\SHA256SUMS')) { $want = $line.Substring(0, 64); $name = $line.Substring(66); $file = [IO.Path]::Combine('C:\path\to\download', $name); if (Test-Path -LiteralPath $file) { $got = (Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash.ToLower(); if ($got -cne $want) { throw ($name + ': FAILED') }; [Console]::Out.Write($name + ': OK' + [char]10); $n++ } }; if ($n -eq 0) { throw 'no archive was checked' }
foreach ($dir in @('C:\path\to\unpack', 'C:\path\to\rdy-0.74.0')) { if (Test-Path -LiteralPath $dir) { throw ($dir + ' exists') }; [void][IO.Directory]::CreateDirectory($dir) }
& (Join-Path $env:SystemRoot 'System32\tar.exe') '-xzf' 'C:\path\to\download\rdy-0.74.0-x86_64-pc-windows-msvc.tar.gz' '-C' 'C:\path\to\unpack'
if ($LASTEXITCODE -ne 0) { throw 'a step failed' }
[void][IO.Directory]::CreateDirectory('C:\path\to\rdy-0.74.0\bin')
[IO.File]::Copy('C:\path\to\unpack\rdy-0.74.0-x86_64-pc-windows-msvc\rdy.exe', 'C:\path\to\rdy-0.74.0\bin\rdy.exe')
& 'C:\path\to\rdy-0.74.0\bin\rdy.exe' '--version'
if ($LASTEXITCODE -ne 0) { throw 'a step failed' }
}
# Add the version's bin directory to PATH in this session:
# $env:Path = 'C:\path\to\rdy-0.74.0\bin;' + $env:Path
# rdy needs SSH_AUTH_SOCK, even when ssh works without it. Set it to the agent pipe:
# $env:SSH_AUTH_SOCK = '\\.\pipe\openssh-ssh-agent'
```

On macOS arm64, for an archive downloaded with a web browser:

```sh
# In Safari, turn off “Open safe files after downloading” before downloading. Keep the original .tar.gz file.
# After both checks pass, remove com.apple.quarantine from the archive before extraction. Skip this command if the archive has no com.apple.quarantine attribute.
cd '/path/to/download' &&
'printf' '%s\n' 'rdy-release namespaces="rdy-release-v1" ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIUyk+U70yjuD/Ixg86ti9BBo0Kc/NL0ps3KAOAIVC/8' > '/path/to/download/release-allowed-signers' &&
'ssh-keygen' '-Y' 'verify' '-f' 'release-allowed-signers' '-I' 'rdy-release' '-n' 'rdy-release-v1' '-s' 'SHA256SUMS.sig' < '/path/to/download/SHA256SUMS' &&
'shasum' '-a' '256' '-c' '--ignore-missing' 'SHA256SUMS' &&
'xattr' '-d' 'com.apple.quarantine' '/path/to/download/rdy-0.74.0-aarch64-apple-darwin.tar.gz' &&
'mkdir' '/path/to/unpack' '/path/to/rdy-0.74.0' &&
'tar' '-xzf' '/path/to/download/rdy-0.74.0-aarch64-apple-darwin.tar.gz' '-C' '/path/to/unpack' &&
'mkdir' '-p' '/path/to/rdy-0.74.0/bin' &&
'install' '-m' '755' '/path/to/unpack/rdy-0.74.0-aarch64-apple-darwin/rdy' '/path/to/rdy-0.74.0/bin/rdy' &&
'/path/to/rdy-0.74.0/bin/rdy' '--version'
```

Add the version's bin directory to PATH in this shell.
Replace `<version-prefix>` with the version prefix, such as `/path/to/rdy-0.74.0`:

```sh
export PATH="<version-prefix>/bin:$PATH"
```

</details>
