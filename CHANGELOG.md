# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [2.2.6] - 2026-12-15

### Changed
- **Long conversations open on the newest messages.** The viewer loads 200 messages at a time and jumps to the window around a search result. It keeps your place when new messages arrive while you read older ones.
- **Codex analytics reads less history.** Global statistics reuse session data across projects and avoid decoding message bodies that the totals do not need ([#906](https://github.com/jhlee0409/omnilogue/issues/906)).
- **Desktop refresh handles replaced files and SQLite updates.** The sidebar can wait briefly for a write to finish. Pausing refresh cancels pending reads, and resuming it catches up with changes.

### Fixed
- Search highlights stay in view when long text wraps. Amazon Q and Kiro replies without timestamps keep their place next to the corresponding question.
- Trae history stored as SQLite blobs now opens. Antigravity CLI usage appears in project statistics, and Z Code totals avoid counting cached and reasoning tokens twice.
- Model retirement notices distinguish requests that are routed to a replacement from requests that fail.

### Breaking
- No breaking changes.

## [2.2.5] - 2026-12-02

### Fixed
- **GPT-5.6 Sol cost estimates use the list price after its promotion** (desktop and WebUI). OpenAI's promotional rate ended on 2026-11-30; from 2026-12-01 the model is $5 / $30 per 1M input / output tokens ($0.50 cache read, $6.25 cache write; $10 / $45 for prompts over 272k tokens; Fast mode $10 / $60). Usage up to and including 2026-11-30 stays priced at the promotional $4 / $20. The deprecated `gpt-daybreak-blue-latest` alias follows. (#647)

## [2.2.4] - 2026-12-01

### Fixed
- **API cost estimates use the rate in effect on the day of each request** (desktop and WebUI). The price table held one rate per model, so when a provider changed a list price on a fixed date (a promotion ending, a deprecated model routed to another), every past request was repriced at the new rate, or all of them at the old one. The table can now record the earlier rates with the last day each one applied (`earlierRates`), and usage is split by that day before it is priced: each request is billed at the rate of its UTC calendar day, and a request with no timestamp at the latest rate. Recorded now: Gemini 4 Carbon and Argon ($2 / $10 per 1M input / output tokens through 2026-11-30, $4 / $20 after), Gemini 3.8, 3.7 and 3.6 Flash ($0.75 / $3.75 through 2026-12-31, $1.50 / $7.50 after), and Gemini 2.5 Pro and Flash, whose requests are routed to Gemini 3.8 Flash and Gemini 3.5 Flash-Lite from 2026-12-01 and billed at those rates. The pricing watch compares the rates in effect today and lists the scheduled changes. GPT-5.6 Sol is unchanged: OpenAI has not published the rate after its promotion. (#647)

## [2.2.3] - 2026-11-29

### Fixed
- **Kiro sessions the Kiro CLI now saves as files are listed, and the Kiro provider is named "Kiro"** (desktop and WebUI). Current Kiro CLI builds write each session as files under the Kiro home (`~/.kiro`, or `KIRO_HOME` when it is an absolute folder that is not a filesystem root, your home folder or one of its parents): `sessions/cli/<id>.json` with `<id>.jsonl`, and, when the IDE or the CLI's newer session store wrote it, `sessions/<workspace>/sess_<id>/` with `session.json` and `messages.jsonl`. The app read only the older `conversations_v2` database in `kiro-cli/data.sqlite3`, so recent sessions never appeared. All three are now read and a folder's sessions are grouped under one project. Tool calls show with their results, failed calls are marked, reasoning shows as thinking and a `/clear` shows as a notice. These two formats are read from community parsers, not from a real install, so a field they do not document (the arguments of a `sess_` tool call) is shown as stored. A conversation in the database also showed its number of history entries as its message count (each is a prompt and a reply), and was dropped from the list when its timestamps were text instead of integers; it now counts its messages and keeps the row. (#846)

## [2.2.2] - 2026-11-29

### Added
- **A Windows build of the WebUI server** (`cchv-server-windows-x64.zip`, holding `cchv-server.exe`) is published with each release, next to the Linux and macOS ones, and listed in `CHECKSUMS.sha256`. Run `.\cchv-server.exe --serve`; see the server guide. (#840)

### Fixed
- **Model retirement dates for Claude Opus 4.5, Grok Build 0.1 and Grok Code Fast** (desktop and WebUI). Claude Opus 4.5 now shows its announced retirement on 2027-01-22, with Claude Opus 5.5 as the replacement. Grok Build 0.1, which xAI stopped serving on 2026-11-19, and Grok Code Fast 1 (with its `grok-code-fast` and `grok-code-fast-1-0825` aliases), retired on 2026-05-15, show as retired instead of active. Their rates are unchanged. (#647)

## [2.2.1] - 2026-11-28

### Fixed
- **Antigravity CLI sessions started through `agy acp` are listed once, under their folder** (desktop and WebUI). `agy acp` writes no line to `history.jsonl`, so these sessions landed in the "Antigravity CLI" project; their folder and title are now read from the CLI's `conversation_summaries.db`. When the Antigravity app is also installed, it keeps a summary row of each CLI session without its messages, and the app listed that row a second time under the folder, where it opened as "No messages"; those rows are no longer listed as app sessions. (#890)
- **Zed threads are grouped by their project folder** (desktop and WebUI). Zed records a thread's folders one per line, and the app read them as a JSON list, so every thread landed in one "unknown" project. Threads now group under the folder Zed shows first. Tool calls show their arguments instead of a `{"type":"json","value":…}` wrapper, a thread Zed has not titled yet is named by its first prompt instead of its id, a compacted thread shows its summary as a "Context compacted" marker, and images attached to a prompt are shown. Sub-agent threads started with `spawn_agent` are no longer listed as threads of their own; they appear in the SubAgent panel of the thread that started them, linked to that call. (#855)
- **Copilot CLI sessions show only your prompts, full tool output and sub-agent runs in their own panel** (desktop and WebUI). Sessions in a folder set by `COPILOT_HOME` are found (the app read `COPILOT_CLI_HOME`, which Copilot does not use). Sub-agent runs started with `task`, which Copilot writes into the same session, were shown inline as if you had typed their prompts and the agent had answered them; they now appear in the SubAgent panel, linked to the `task` call. Skill instructions Copilot adds as hidden messages are no longer shown as your prompts. An edit's result shows the diff Copilot keeps for display, a call without a result shows the error message instead of raw `{"code":…,"message":…}` JSON, and a shell command that exited with a non-zero code is marked as failed. Reasoning summaries are shown, and an `apply_patch` call's patch text shows as its input. (#853)
- **VS Code Copilot Chat tool calls show their commands, arguments and output, and chats from windows without a folder are listed** (desktop and WebUI). A tool call showed only VS Code's one-line summary ("Ran `…`") as its result and the "Running …" sentence as its input. A terminal call now shows the command it ran and its output, and is marked failed when the command exits with a non-zero code. Other tools show their recorded arguments and output, and a failed call shows its error. Chats started in a window with no folder open, which VS Code keeps outside any workspace, appear as one project. A chat you renamed is titled by its name, and reasoning VS Code stores in pieces is shown. When VS Code shortened or cleared part of a chat, the old version is no longer shown alongside the new one. (#854)
- **Cursor Agent sessions show their tool calls, and notices Cursor adds are no longer shown as your prompts** (desktop and WebUI). A reply that only called tools was dropped, so whole steps of a session were missing; each tool call is now shown with its name and arguments. Cursor records no tool output in this transcript, so none is shown. The messages Cursor adds after a sub-agent or a background command finishes ("The above subagent result…") no longer appear as prompts you typed. The `[REDACTED]` marker Cursor writes for hidden reasoning no longer shows inside a reply. Sessions saved as `agent-transcripts/<id>.jsonl`, an older layout, are listed. Transcripts in a folder set by `CURSOR_DATA_DIR`, and session titles and Cursor ACP sessions in a folder set by `CURSOR_CONFIG_DIR` or `XDG_CONFIG_HOME`, are found. A session's message count now matches what it shows. (#856)
- **Amazon Q CLI file reads and edits show in their cards, and failed tool calls are marked** (desktop and WebUI). `fs_read` and `fs_write`, the CLI's own file tools, showed as raw tool names with their arguments. A one-file line read now shows as Read, creating a file as Write and a text replacement as Edit; other `fs_read`/`fs_write` operations keep their own name. A tool result recorded as JSON (for example from `use_aws`) was empty and now shows its JSON, and a result with several parts shows all of them. A call the CLI recorded as failed or cancelled is marked as failed, and the session list shows whether a session used tools or had errors. (#845)
- **Kilo Code: tasks from Kilo's old CLI are listed, a migrated task is shown once, and `KILO_DB` is honoured** (desktop and WebUI). Tasks the earlier Kilo Code CLI saved under `~/.kilocode/cli/global` were never read; they are now listed with the other Kilo Code tasks. When Kilo's extension had copied an old task into its new store, the task was listed twice, once from each store; it is now listed once, from the new store. A Kilo database set with `KILO_DB` is found. `KILO_HOME`, which Kilo does not use, is no longer read. (#850)
- **Continue sessions show their tool calls and results, and an untitled session is named by its first prompt** (desktop and WebUI; PearAI too). Continue keeps each tool call with its arguments, status and output. The app only noted that a session had used tools, so a reply that called tools showed as an empty message. Each call now shows with its arguments and its output. A call that errored or was canceled is marked as failed, and the session list shows sessions with errors. Reasoning and the separate thinking and tool messages Continue can record are shown, each result once. "New Session" and "Untitled Session", the titles Continue gives a session before it is named, are no longer used as titles or treated as renames. The session's first prompt is shown instead. (#851)
- **PearAI Search conversations and PearAI agent tasks are listed** (desktop and WebUI). PearAI saves a "PearAI Search" conversation in a separate part of the session file, so those sessions appeared empty and were left out. They are now read. Tasks from the PearAI agent, PearAI's version of Roo Code, are now listed with the other Cline-family tasks, and Cline-family extensions installed in the PearAI editor are found. A Roo Code task list kept in VS Code's settings storage is now found too: VS Code stores it under the extension's published name, in different capitals from the folder name the app looked it up by. (#852)
- **Grok CLI sessions show only your prompts, and failed tool calls are marked** (desktop and WebUI). Grok also saves the context it adds to a conversation (system reminders, task-completion notices) as user messages, so a session showed several prompts you never typed; only your own prompts are shown now, without the `<user_query>` wrapper. A tool call that failed (a command that exited non-zero, a file that could not be read) is marked as failed, using the outcome Grok records beside the conversation. A session's message count matches what it shows. A project whose folder name was too long to store is named by the folder Grok saved for it. (#859)
- **Antigravity sessions show each tool call's result and mark failed calls** (desktop and CLI, desktop app and WebUI). Antigravity saves a tool's result as its own step after the call, without naming the call. The desktop app showed these results as separate assistant replies, and the CLI app showed only the step type, so no call had its output. Each result is now shown with the call it answers, without the `Created At:` / `Completed At:` lines, and a call that errored or a command that exited with a non-zero code is marked as failed. CLI sessions also show the model's thinking and its tool calls. Your prompts are shown without the `<ADDITIONAL_METADATA>` and settings blocks Antigravity adds to them. (#862)
- **CodeBuddy sessions show only your prompts and are named as CodeBuddy names them** (desktop and WebUI). CodeBuddy writes hook output, the `/compact` instruction, the prompt it sends to continue after a compaction and teammate messages as user records; they were shown as prompts you typed and are now hidden, as CodeBuddy hides them. The compaction summary is shown as a "Context compacted" marker. Reminders, local command echoes and task notifications CodeBuddy adds to a prompt are removed from it, and a prompt is shown without its `<user_query>` wrapper. A session renamed in CodeBuddy shows that name, else CodeBuddy's generated title, else its latest topic. A session's message count matches what it shows. Sessions in a folder set by `CODEBUDDY_CONFIG_DIR` are found. (#864)
- **Trae CN is detected, and a Trae session whose messages cannot be read says why** (desktop and WebUI). The app looked only in Trae's own data folder, so Trae CN (`Trae CN`) was never found; both editions are read now. Trae CN keeps a workspace's session list where the app reads it but the messages in an encrypted agent database, so those workspaces were dropped as empty. Their sessions are now listed, dated by the time in their id, and open to a notice that Trae keeps the messages in an encrypted database the app cannot show. The database is not read. (#865)
- **claude.ai exports show one branch of an edited or regenerated conversation** (desktop and WebUI). Recent claude.ai exports no longer record which branch of a conversation is current, and the app then showed every branch in export order, so a regenerated reply appeared next to the one it replaced. The conversation now follows, at each edit or regeneration, the newest reply or prompt, as other export readers do; this can differ from claude.ai if you switched back to an older branch there. Context claude.ai adds to a turn (`injected_prompt_block`) is no longer shown as raw JSON. (#866)
- **Cline, Roo Code and Kilo Code tasks show your first prompt as yours, the assistant's questions as the assistant's, tool activity as tool calls, and no bookkeeping** (desktop and WebUI). The prompt that starts a task was shown as an assistant reply (Cline records it as a `task` entry, and Roo Code and Kilo Code record it as their first text before any request), while the assistant's follow-up questions and plan or act-mode replies were shown as if you had written them. Questions now show the question, its offered choices and the choice you picked, instead of raw `{"question":…,"options":…}` JSON. MCP requests, browser actions, sub-agent runs and generated images, which showed as raw JSON, are now tool calls with their results (a browser page's logs, URL and screenshot; an MCP response; the sub-agents' final status) or a notice with the image's path. Retry and rate-limit timers, checkpoints, context-condensing and truncation markers, MCP request starts and the too-many-tools warning are no longer shown as replies; a sub-task result and a codebase search show as results, and diff errors, `.rooignore` blocks and condensing errors as notices. Tasks missing from a stale or absent task list are found from their own folders (`history_item.json`, or `ui_messages.json` and `task_metadata.json`) and listed once. (#849)

## [2.2.0] - 2026-11-25

### Added
- **Expand long messages by default** (desktop and WebUI). An optional view setting, off by default, opens messages longer than the 12-line preview already expanded instead of behind "Show more". Turn it on from the gear menu's View section, the desktop View menu or the ⌘K palette ("Expand or Collapse Long Messages by Default"); it is saved in `settings.json` and applied in every window. A message's own Show more / Show less choice still wins, and thinking blocks, tool results, tables and diffs keep their own collapsed default. (#574)
- **Every assistant in a shared folder is one click away** (desktop and WebUI). When several assistants worked in the same folder, its project row lists one assistant's sessions; the others were reachable only from the right-click menu. Expanding the row now shows a chip per assistant with its session count, and choosing one lists that assistant's sessions. The row's count is the total for all of them, and its tooltip gives each assistant's count.
- **Session-format check for bug reports** (desktop and WebUI server). `--audit-providers` reads the latest sessions of every assistant on this computer, through the same loaders the app uses, and prints counts that show when an assistant changed its format: message and block types, unknown block types, tool names, tool calls without a result, instructions shown as replies, sessions without a title or that load empty. No conversation text, paths or project names are printed. `--sessions N` sets how many sessions per assistant (default 10); `--output <file>` writes the report to a file (needed on Windows). See the user guide.

### Fixed
- **Cursor's current tools use the file, edit and command cards** (desktop and WebUI). Calls recorded under Cursor's current tool names (`search_replace`, `write`, `read_file_v2`, `run_terminal_command_v2`, `grep`, `todo_write`) showed as generic tool rows; they now use the Edit diff, Write, Read, Bash, Grep and to-do cards, and a `read_file` call shows its file path.
- **Injected context is a collapsed card, not a message from you** (desktop and WebUI). Context the client adds to a user turn, such as Codex's `<environment_context>` (folder, shell, permissions) or a lone `<system-reminder>`, was shown as a large user speech bubble of raw tags. It is now a collapsed "Injected context" card; a search still shows it in full.
- **Codex instructions are no longer shown as replies** (desktop and WebUI). The instructions Codex sends to the model at the start of a session (its memory guide, multi-agent role, skills list, permissions) were shown as assistant messages, several per session. They are now collapsed "System Prompt" cards, as other assistants' system prompts are.
- **Cursor tool calls show their results and inputs** (desktop and WebUI). Current Cursor stores a tool's output separately from the chat bubble, so every tool call showed "No result recorded"; file contents, command output and edit results now appear, and a call the user rejected is marked as failed. Tools that record their arguments only in a second field (such as `edit_file_v2`) show them instead of an empty input.
- **Gemini CLI sessions have titles** (desktop and WebUI). Sessions for which Gemini CLI wrote no summary were all titled "Session summary not found."; they are now titled by their first prompt.
- **Bold and italic work next to Korean, Japanese and Chinese text** (desktop and WebUI). Markdown left `**"표현"**이` or ``**`git restore`**으로`` unbolded, with the asterisks showing, because the closing `**` follows punctuation and a particle comes right after it. Assistant replies in these languages now render as their authors meant; other text is unchanged.
- **Thinking previews show plain text** (desktop and WebUI). A collapsed thinking block previews its first line; Gemini thoughts start with a `**Subject**` line, which showed its asterisks.
- **One Windows folder is one project row for every assistant** (desktop and WebUI). Assistants record the same Windows folder as `C:\Code\app`, `c:/Code/app` or `/c:/Code/app` (Copilot), and the project list merged rows only when the spelling matched exactly, so one folder could take three rows. Rows are now merged ignoring separators, the leading slash, a trailing separator and case (Windows paths only). The path shown is unchanged. (#833)
- **llm sessions logged by llm 0.32 and newer are shown** (desktop and WebUI). llm 0.32 moved its log to a new set of tables (`threads`, `turns`, `messages`, `parts`) and stopped writing the old `responses` table, so every session logged since the upgrade was missing and the llm project stayed empty or showed only older history. Each thread is now a session, rebuilt message by message with its tool calls, tool results (a call that raised is marked as failed), system prompt, per-turn model, token usage and time; search covers them too. Databases that hold both the old and the new tables list a continued conversation once. (#861)
- **Kimi Code sessions from managed workspaces are listed** (desktop and WebUI). Kimi Code's desktop app and `kimi web` keep sessions under `wm_…` workspace folders, and the app only looked in `wd_…` ones, so those sessions never appeared. Project names and folders now come from Kimi Code's `projects.json` (the `workspaces.json` the app looked for is never written), and a reply shows the model that answered instead of the model alias from your config once its turn has ended. Injected notices that are not `<system-reminder>` blocks are no longer shown as messages you typed. (#858)
- **Goose shows only the conversation you had** (desktop and WebUI). Goose stores its own per-turn `<turn-context>` notes, sub-agent delivery notices and `final_output` reminders as user messages marked not user-visible, and keeps sub-agent runs and `--no-session` runs in the same session table; all of them were listed as prompts or sessions. They are now hidden, as in Goose. Tool calls that Goose records as `success` with `isError: true` (a failing `npm test`, an unavailable tool) now show as failed, a failed assistant turn (provider error, action limit reached) shows its error text instead of vanishing, and an image a tool returned (`read_image`) is shown. (#847)
- **Qwen Code sessions show their `/rename` title, hide the CLI's own messages and show failed commands as errors** (desktop and WebUI). A session renamed with `/rename` (or titled by Qwen Code) was still named by its first prompt; it now shows that title, read from the transcript or the session's `.title.json` file. Cron prompts and other messages Qwen Code writes on its own behalf were listed as messages you typed and could become the session title; they are now hidden (background-task completions still appear as agent updates). A failed shell command showed its result as raw `{"error": …}` JSON; it now shows the command output and is marked as failed. (#857)
- **Aider prompts, times and counts are right** (desktop and WebUI). A prompt of several lines showed as one message per line, every time was shifted by your UTC offset because Aider's local clock time was read as UTC, a session's message count was an estimate that differed from the messages listed, an extra empty untitled session appeared before the first one, and the continuation lines of a multi-line command banner showed as an assistant reply. A prompt is now one message (blank lines kept as paragraph breaks), times are converted from your local time, the count matches the messages shown, the empty session is gone and the whole banner stays together. (#844)
- **Crush sessions load in order, with shell commands, images and sub-agents** (desktop and WebUI). A prompt and its reply written in the same second could show the reply first, and a tool turn inside one second could scramble the whole transcript; messages now follow the order Crush wrote them. Commands you ran with `!` in Crush were missing and now show as a Bash call with their output (a non-zero exit code marks the call failed). An image a tool returned (such as `view` of a PNG) now shows in its result. Sub-agent runs (`agent_dispatch`, `agentic_fetch`) were listed as sessions of their own; they now appear under the session that started them in the SubAgent panel, linked to the call that spawned them. Projects Crush has opened are now found from its own project list, including projects outside the usual code folders or with a custom `--data-dir`. (#848)
- **ForgeCode tool calls show their results, and your prompts show as you typed them** (desktop and WebUI). ForgeCode's tool results carry only the call's id and keep their text in `output.values`, so every call showed "No result recorded" and the result held a raw `{is_error, values}` dump. Each result now sits under its call with the tool's own text, and a result ForgeCode marks failed is shown as failed; a `shell` result whose `exit_code` is not 0 is shown as failed too, although ForgeCode records it as not an error. Your prompts were shown inside ForgeCode's `<task>…</task>` / `<feedback>…</feedback>` and `<system_date>` wrapper, which also matched in search; they now show as you typed them. (#863)
- **Cline's own reminders are no longer shown as messages from you, and prompts lose their wrapper** (desktop and WebUI). When the model ends a turn without calling its completion tool, Cline adds a user-role note ("[SYSTEM] This run is not complete until you call … submit_and_exit"); in a looping session these made up most of the "your messages", and they inflated message counts. Cline also stores every prompt inside `<user_input mode="act">…</user_input>` tags, which showed up around your text and in titles of sessions without a saved title. The reminders are now left out and prompts show as you typed them. (#849)
- **Mistral Vibe sessions keep their earlier turns after a compaction** (desktop and WebUI). After Vibe compacted a session's context, the app showed only what Vibe feeds the model afterwards: three injected wrapper messages (a preamble, the summary and a note about reduced items) displayed as if you had written them, and none of the turns that came before. Sessions now show the whole conversation from Vibe's own history, with each tool call next to its result and a "Context compacted" marker where the compaction happened. A tool call Vibe reports as failed, skipped or cancelled is marked as failed. Sessions without that history still show the checkpoint, minus the injected wrappers, with the summary kept as a compaction marker. (#860)

## [2.1.1] - 2026-11-23

### Fixed
- **WSL project lists and searches no longer hold up other requests** (desktop on Windows, with WSL History Scanning on). Finding the WSL distributions, asking each for its home folder, locating their Claude Code folders and reading their GitHub Copilot history over `\\wsl.localhost` now run in the background instead of on the threads that answer the app's other requests. (#827)
- **Turning live refresh back on updates the open session** (desktop). A session written to while **Live refresh** was off stayed as it was until its file changed again. Turning the setting on now refreshes the open session and its project's session list once, the way a live update does (it waits while you are scrolled up), in every window. (#828)
- **Quick changes in one window are no longer lost while another window saves** (desktop, several windows). If another window saved favourites, names or settings while this window was saving, this window could drop its own save for a moment, and a second quick change (two Live refresh toggles, a star and a rename) could undo the first. Every save is now numbered, and each window keeps the newest copy whether its own answer or the other window's announcement arrives first. (#829)

## [2.1.0] - 2026-11-22

### Added
- **Logs for bug reports** (desktop and WebUI server). The backend's log lines (startup, file watcher, provider and WSL errors, panics) were dropped because no logger was installed. The desktop app now writes them to the OS log folder (2 MB per file, 3 files kept; each line is written as it is logged, so a hard freeze keeps what came before it), and **Help → Open Log Folder** (also in the ⌘K palette) opens that folder. `cchv-server` writes them to stderr; `RUST_LOG` sets the level (default `info`). App events, paths and errors only, never conversation text. (#821)
- **Turn off live refresh** (desktop). Since v2.0.0 the desktop app watches the history folders and walks them at launch so open sessions update as they change. **Gear menu → View → Live refresh**, the View menu and the ⌘K palette ("Turn Live Refresh On or Off") now switch this off: the watcher stops at once, does not start at the next launch, and sessions update when reloaded. On by default; saved with the other app settings and applied in every window. The WebUI server keeps its own watcher. (#820)

### Changed
- Refreshed the public website with real Omnilogue screens, localized platform downloads, and separate desktop and self-hosted setup paths.
- **Model prices re-audited on 2026-11-22** (desktop and WebUI). Every entry was checked against the providers' official pricing and deprecation pages. Newly priced: Claude Fable 5.2 and Mythos 5.2, GPT-6.2 Astra and Sol, GPT-6.1 Terra, GPT-6 Cyber, the GPT-5.x / o3 pro models (which were billed at their base model's rate by prefix, as Fable 5.2 was at Fable 5's), Gemini 4 Carbon, Argon, Neon and Hydrogen, and MiniMax M3.1 Flash. Retirement dates now shown: GPT-5 / 5 mini / 5 nano / o3 (2026-12-11), Gemini 2.5 Pro and Flash (2026-12-01), GPT-4o / 4o mini / 4.1 / 4.1 mini (2027-01-14), GPT-5.5 Cyber (2027-02-01), GPT-5.3 Codex / 5.4 nano / 5.1 (2027-04-01). No existing rate changed. (#647)

### Fixed
- **Less load right after launch** (desktop; WSL parts on Windows). Looking into a report of Windows freezing about a minute after start (#819): the desktop file watcher no longer watches VS Code's `workspaceStorage` (no event was ever produced from it, but the whole folder, extension caches included, was walked at launch) or network paths such as a `\\wsl.localhost\…` custom Claude folder (still read, no longer watched). With WSL scanning on, each distro's home is asked from `wsl.exe` once per run instead of on every scan and message search (a failed lookup is retried after a minute), without a console window and with a 15-second limit, and Docker / Rancher Desktop helper distros are skipped. Parallel history scans leave one CPU core free. (#819)
- **Messages sent while Claude Code is working are shown** (desktop and WebUI). A message typed while Claude Code was still answering (Enter mid-turn, in the CLI or Claude Desktop) is recorded as a queued-command attachment, not a user line, so the viewer dropped its text and the reply looked unprompted. It now appears as a user message at that point, is included in exports and statistics, and is found by message search. Queued task notifications are not user input and are unchanged. (#815)
- **README explains finding other assistants and WSL limits.** The Installation section notes that startup scans Claude Code only, points to **Sort and filter → Find other providers**, and says that WSL History Scanning covers Claude Code and GitHub Copilot (run `cchv-server` inside WSL for other assistants there). (#816)
- **Scoped ⌘K search finds every match for the other providers too** (desktop and WebUI). Gemini, Cursor, OpenCode, Copilot and the other providers whose search stops at the result limit before it knows the filters are asked for all their hits when a project, session, date, message-type or tool filter is set, and only then cut to the limit, so a one-project search no longer returns fewer matches than exist. An unfiltered search is unchanged. (#806)

## [2.0.0] - 2026-11-19

**Omnilogue 2.0** is the first major release under the new name, formerly Claude Code History Viewer. The app retains its installation identifiers and existing user-data locations for in-place updates.

### Highlights
- Work across independent desktop windows, with shared preferences and live transcript updates.
- Browse conversation branches, jump between steps, and inspect API requests recorded in Claude Code sessions.
- Read Claude.ai exports, deleted-session prompt history, Hermes, Qoder and Cursor ACP sessions.
- Inspect usage coverage and billed subagent runs; install the desktop app as a Flatpak on Linux.

### Security
- Updated SQLite, ZIP, TLS and Zstandard dependencies to address security advisories. The built-in updater continues to use the published NSIS, AppImage and macOS tarball formats.

### Added
- **View a claude.ai account export** (desktop and WebUI). Settings → Claude.ai Exports → "Add claude.ai export…" takes the zip you get from claude.ai (Settings → Privacy → Export data) or the folder it was extracted to, and shows its conversations under a read-only Claude.ai provider: grouped by claude.ai Project (from `projects.json`), the rest under one "Claude.ai" project, with titles, timestamps, text, thinking, tool calls and results, and attachments as name/type/size cards; for an edited conversation, the branch claude.ai shows. They are searchable with ⌘K next to your coding-assistant history. The export is read in place (a zip is never extracted to disk; entries are looked up by name only, and reads are capped at 1 GiB) and never written; removing it from Settings only forgets it. Exports record no token usage, so their conversations are not counted in the usage statistics. In the WebUI the path must be in the server's Downloads, Documents or Desktop folder. (#674)
- **Qoder provider** (desktop and WebUI). Browse Qoder (Alibaba) sessions from the CLI and desktop app (`~/.qoder/projects`, or `QODER_CONFIG_DIR`), Qoder CN (`~/.qoder-cn/projects`, or `QODERCN_CONFIG_DIR`) and the Qoder IDE's agent store (`Qoder/SharedClientCache/cli/projects` in the app data folder), grouped by working folder, with tool calls, thinking and subagent runs. A message recorded with the `auto` model shows the model slot Qoder selected; usage Qoder writes as all zeros (managed models without `QODER_EXPOSE_TOKEN_USAGE`) counts as not recorded, never as zero tokens. — 33 assistants in total (#339)
- **Several windows** (desktop). File ▸ New Window (⌘N on macOS, Ctrl+Shift+N on Windows and Linux, also in the ⌘K palette) opens another window, and a sidebar project's or session's right-click menu has **Open in New Window**. Each window has its own tabs, navigation and selection; theme, language, text size and the other preferences, session names, favourites, hidden projects and custom folders changed in one window apply in every open window. The menu bar acts on the window in front. A second launch still brings the open app forward (its `--session` opens in the window in front) instead of starting another copy. Each window remembers its size and place; on relaunch only the main window comes back, with its tabs. (#656)
- **Cursor ACP sessions** (desktop and WebUI). Chats with Cursor inside JetBrains IDEs (GoLand, IntelliJ IDEA, …), which run through the Agent Client Protocol bridge and keep their own store in `~/.cursor/acp-sessions/<id>/` (`%USERPROFILE%\.cursor\acp-sessions` on Windows), now appear under their own **Cursor ACP** provider, grouped by workspace and titled as in the IDE. Prompts, replies, reasoning, tool calls and their results are shown in order, timed from the store's turn records; the store is opened read-only. Parts of the store the viewer cannot decode are skipped and counted, and the session says how many. (#576)
- **Hermes Agent provider** (desktop and WebUI). Browse Hermes Agent (Nous Research) CLI, desktop and gateway sessions from `state.db` in `HERMES_HOME` (default `~/.hermes`, `%LOCALAPPDATA%\hermes` on Windows), including every `profiles/<name>/` store, with tool calls, reasoning, and the session token usage and cost Hermes records. The store is opened read-only. A session's totals and cost are attached to its last assistant message, so date-filtered statistics count them on that message's day. — 32 assistants in total (#430, #665)
- **Inline token usage on messages** (desktop and WebUI). An optional view setting, off by default, shows each assistant message's input and output tokens (and cache read/write when the message used the cache) right in its header, beside the model, so a session can be scanned for its costly turns without opening each ⓘ tooltip. Turn it on from the gear menu's View section, the desktop View menu, or the ⌘K palette ("Show or Hide Message Token Usage"); the desktop app keeps the choice in `settings.json` across restarts. A counter the history did not record shows "—" (Not recorded), never 0. (#570)
- **Clear the sessions of a missing location** (desktop and WebUI). Right-click a project under **Unavailable locations** and choose **Clear sessions…** to move the sessions recorded for that folder to the system trash. Before anything moves, the dialog lists every file and folder that will go to the trash with the exact count, and every project or session it leaves alone and why. Claude Code, Codex and Cursor Agent sessions can be cleared. Cursor and ForgeCode (which delete permanently) and providers without session delete are listed as not cleared. You must confirm that you deleted the folder yourself, because a folder can look missing when it is on a disconnected drive, a network share or another computer. Each session is checked again just before it moves: if the folder is back or the session has moved, it stays and its row says why. A trash failure is reported, never turned into a permanent delete, and a failed list refresh is reported separately from the clear. The WebUI's read-only mode blocks it. (#780)
- **Prompts of deleted Claude Code sessions** (desktop and WebUI). Claude Code prunes old transcripts (after 30 days by default) but keeps every prompt you sent in `history.jsonl`. Prompts whose transcript no longer exists now appear under their project as read-only "Prompt history (transcript deleted)" sessions, one per session (entries from before Claude Code recorded session ids are grouped by time), with pastes expanded where their text is still kept. Only your prompts survive: no replies, tool calls or token usage, so they add nothing to the statistics, and they cannot be renamed, moved, deleted or resumed. They are found by message search, and a project whose transcripts are all gone stays listed. Custom Claude folders are read the same way. (#764)
- **Flatpak bundle for Linux** (desktop). Releases include `Claude.Code.History.Viewer_<version>_x86_64.flatpak` (app id `io.github.jhlee0409.Omnilogue`, GNOME 51 runtime). The sandbox reads the home folder and writes only to the assistants' history folders where the app renames or deletes, its own settings and Downloads; deleted sessions go to the system trash through the Trash portal, and Cursor conversations cannot be deleted there. The update dialog opens the release page instead of installing in place. See `LINUX_BUILD.md`. (#453)
- **Step through a turn** (desktop and WebUI). ⌘⌥↑ / ⌘⌥↓ in the Mac app, Alt+Shift+↑ / Alt+Shift+↓ on Windows, Linux and in the WebUI (⌥⇧↑ / ⌥⇧↓ on macOS) move the message list to the previous or next step of the turn in view — an assistant reply, or a tool call with its result — without leaving the turn. The prompt jump (Alt+↑ / Alt+↓) still moves between turns. Turns are the Messages panel outline's, a step that has not been drawn yet is scrolled to, and the keys are left alone in text fields and dialogs. Also in the ⌘K palette and the desktop Go menu ("Previous Step in Turn", "Next Step in Turn"). (#783)
- **The sidebar filter tolerates abbreviations and typos** (desktop and WebUI). Besides names that contain the query, project and session names now match an abbreviation of consecutive words (`cchv` finds `claude-code-history-viewer`, `hisview` finds "history viewer"), the query's words in any order (`bug login` finds "Fix login bug"), and words of 4+ letters with one typo (`histroy` finds "history"). Everything that matched before still matches; paths and session ids still match only as typed, and queries under 3 letters only as substrings. Message search scoped to the sidebar filter (⌘K) follows the same matches. (#659)
- **Forked conversations show one branch at a time** (desktop and WebUI). When a Claude Code session was edited at an earlier prompt, rewound (`/rewind`) or resumed at an earlier message, the old continuation stays in the file next to the new one, and the transcript used to show both interleaved in file order. It now shows the path Claude Code itself resumes (the leaf its last `last-prompt` record names, else the last entry written) and puts a "Branch ‹ 2 / 3 ›" switcher at each fork, keyboard reachable and labelled for screen readers, that swaps everything after the fork for another version. Search, the navigator and outline, prompt/step jumps and export follow the branch being shown; opening a message from global search or a link switches to the branch that holds it. Parallel tool calls, hook attachments, sidechains, subagent transcripts and compaction boundaries are not forks, and sessions without forks are unchanged. Pi and oh-my-pi sessions, whose records form the same tree, are handled the same way. The forks are read from the whole session, so they work with the newest-page window; a branch older than the loaded window is paged in when chosen. (#782)

### Changed
- **OpenCode and Kilo subagent runs nest under their spawning session in the sidebar** (desktop and WebUI). Expand a session's run badge to open its children and their own runs. A parent's activity includes its runs, so it moves up when a run is active. Project session counts now show top-level sessions, with subagent runs in a tooltip. Search results and links can still open runs directly; sessions whose parent is missing remain top-level. (#577)
- **OpenCode and Kilo subagent runs count under the session that spawned them in project and global statistics** (desktop and WebUI). A subagent run is no longer listed as a session of its own in the Token Statistics session list, the project summary, session comparison or the usage breakdown; under *Billing Total* its usage is added to its parent, so project and global totals are unchanged and equal the sum of their sessions. *Conversation Only* now leaves subagent runs out, as it does for Claude Code, and project and global session counts include top-level sessions only. The Billing Breakdown card now splits OpenCode, Kilo and Z Code usage into *Conversation Only* and *Non-conversation* (their subagent runs) at the session, project and global level. Runs stored in OpenCode 2.x session tables are rolled up too. (#577)

### Security
- **History files are opened without following a link** (desktop and WebUI). The usage statistics, message search, session, subagent and project lists, session loading, recent edits and archives check each history file when they open it, not only when they list it: a session or subagent file replaced by a symbolic link or a named pipe after it was listed is refused instead of read or waited on. (#698)
- **The same check covers the session rename, `--export` and the Vibe watcher, and Windows.** Renaming a Claude or OpenCode session, the CLI export and the file watcher's Vibe `meta.json` read go through it too; on Windows the opened file must be the one that was checked, and the statistics cache keys its entries by the file itself, so a file swapped in at a cached path is never answered with another file's statistics. (#712)

### Fixed
- **Cursor Agent replies are labelled "Cursor Agent"** (desktop and WebUI). Their header showed the raw id `cursor-agent`; assistant messages now take their provider's display name. (#576)
- **Session token statistics no longer stall on a named pipe.** A named pipe or folder named like the session is refused with an error instead of stalling the desktop request. (#700)
- **Cline sessions open again** (desktop and WebUI). A Cline session, from the VS Code extension or the current session store, opens in the viewer and counts in the session, project and global statistics; it used to fail with `Invalid Cline path`. (#707)
- **Recent edits and subagents of other providers no longer error in the WebUI.** A project or session of oh-my-pi, Pi or another file-based provider without recorded edits or subagents is answered with none instead of HTTP 500 `Path is outside the configured history directories`, and its files are never read as Claude history. (#643)
- **The current search match is visible in a tool row's head.** The current match is now underlined in its text colour, so it stands out from the current message's highlight (which has the same colour as the match) in the light, dark and high-contrast themes, for example in a NotebookEdit path or a collapsed row's target. (#736)
- **Session Details KPI captions are no longer cut off on phones with larger text.** "Tokens/Message" can wrap after its slash, and a tile whose caption or value needs more room moves onto its own row instead of running past the card's edge. (#719)
- **Loading earlier messages keeps your place on the first frame again** (desktop and WebUI). When an earlier page loads above the transcript (scrolling to the top, or a search jump into an older page), the message you were reading no longer slips off screen for a moment before snapping back, so a jump to a search match settles about 60 ms sooner. (#778)
- **Live refresh works in the desktop app again.** The desktop file watcher was never started, so an open session and the session list only updated on a manual refresh. One watcher now starts with the app, over the same history folders the WebUI watches (`~/.claude/projects`, custom Claude directories and the other providers' stores), is shared by every window, follows changes to the custom Claude directories, and stops when the app quits. (#804)
- **Same-named projects stay apart in ⌘K message search for every provider** (desktop and WebUI). Message hits from Cursor, OpenCode, Kilo, Gemini, Copilot and every other provider now carry the project they are listed under, as Claude Code and Codex hits already did: two projects that share a folder name (`client-a/app` and `client-b/app`) get two message groups, a project-scoped search or one scoped to the sidebar filter selects exactly the project shown, and a location is added only to groups whose names collide. Antigravity desktop sessions count under their workspace project in the global statistics instead of one project for the whole store, so same-named workspaces are two Top Projects rows and the project count is no longer short. (#672)
- **Aider, Cline and Crush search hits open their listed sessions** (desktop and WebUI). Aider hits select the right chat, Cline extension tasks without a working directory appear under `unknown`, and Crush projects with only message records appear in the project list. For these providers, project and session filters apply before the ⌘K search limit, so hits from elsewhere no longer crowd out the selected scope. (#806)

## [1.32.2] - 2026-10-20

Patch release for Recent Edits; upgrade if you use Codex, OpenCode or Kilo.

### Fixed
- **Restore in Recent Edits only writes a recorded whole-file version** (desktop and WebUI). For an edit recorded as a patch or a partial change (Codex patches, OpenCode and Kilo edits, or an edit whose result could not be reconstructed), the Restore button is disabled and says why, and restoring such content is refused instead of writing it over the file. Recorded whole-file versions (Claude edits and writes, OpenCode and Kilo writes) restore as before. (#682, backported; #705)

## [1.32.1] - 2026-10-20

Patch release for the WebUI server mode (`--serve`); upgrade if you run the WebUI.

### Security
- **History readers stay inside the history folders** (desktop and WebUI). The session list, subagent list, project list, message search, recent edits, usage statistics, archives and the list of sessions about to expire no longer read a session or subagent file through a symbolic link inside a Claude history folder. A project folder under `projects/` that is itself a link is no longer counted in the global summary; that project's own statistics are unchanged. (#691, backported; #696)

### Fixed
- **A folder named like a session file no longer stalls loading.** History readers open regular files only: an entry in a history folder that is named like a session but is not a file is skipped by the lists and archives and refused when opened directly, instead of stalling the request. (#696)
- **WebUI: an empty Claude folder means the default one.** Requests that leave the Claude folder empty (project list, search, global statistics) read `~/.claude` instead of a `projects` folder in the server's working directory. (#693)

## [1.32.0] - 2026-10-11

### Added
- **Jump between prompts with Alt+↑ / Alt+↓** (⌥↑ / ⌥↓ on macOS). Moves the message list to the previous or next prompt you typed (slash commands included), with or without the Messages panel open. Ignored in text fields and dialogs, and it also works with focus in the project tree. (#629, #630)
- **Session minimap** (opt-in): a strip beside the message list that shows the whole loaded session as colored blocks by row kind, with a box for the visible part; click or drag to move. Turn it on in the settings menu → View → Show session minimap, or with ⌘/Ctrl+Shift+F. (#599, #634)

### Fixed
- **Restore preview in Recent Edits**: the confirmation now shows what restoring will change in the WebUI too (it read project files through a generic endpoint the WebUI refuses), and opening it no longer crashes when the file differs. (#640, #641, #642)
- **Restore safety**: restore and its preview refuse a symlinked target or parent directory, the preview skips files over 5 MiB and non-regular files, and the restore's temporary file is always created fresh. (#641)
- Restoring from Recent Edits uses the row's current project scope instead of a stale one. (#633)
- **Pricing**: Claude Sonnet 5.5 cache reads are $0.10 per million tokens (lowered by Anthropic on 2026-10-07); Claude Haiku 5.5 is priced, including its higher rate for prompts over 100,000 tokens; Gemini Nano Banana image generation is no longer priced as text. Aggregate stats now apply the long-context rates of GPT-6 Sol / 6.1 Sol / 6 Luna / 6 Astra and Grok 4.7. (#639)

### Internal
- The weekly pricing watch lists feed values already verified as feed artifacts separately instead of re-flagging them. (#638)
- Serena project config moved to the Serena 1.7 schema, with the Rust language server enabled. (#636)

## [1.31.0] - 2026-10-04

### Added
- **Custom arguments for session resume, per CLI.** Settings → Session Resume lets you add extra flags for each assistant's resume command (for example `--dangerously-skip-permissions` for Claude Code). They apply to both "Copy resume command" and "Open in terminal", with a live preview and inline validation. Dangerous flags are highlighted, and resuming several sessions with one asks for confirmation. (#509, #595, #628)

### Fixed
- **Claude Opus 5.5 cost was overstated.** Opus 5.5 sessions were priced at Opus 5 rates; they now use Opus 5.5's own $4 / $20 (cache reads $0.20), including model ids with a `[1m]` suffix. (#625)
- Pricing added for GPT-6 Sol, GPT-6.1 Sol, GPT-6 Luna, GPT-6 Astra, Gemini 3.8 Flash, Grok 4.7 and Claude Sonnet 5.5. Claude Sonnet 4.5 shows its announced retirement on 2026-11-30. (#625)
- The Messages panel marks a row as failed when any of its task notifications failed, not only the first, and ToolSearch's "Tool loaded." note no longer shows as a typed prompt. (#626)
- Windows: file-watch events use plain paths, so the open session refreshes when its file changes; settings and export paths on network shares (UNC) are matched correctly. (#604, #624)

### Internal
- Tests updated for Rust 1.99's `clippy::assert_is_empty` lint. (#627)

## [1.30.0] - 2026-10-01

### Security
- **WebUI server mode (`--serve`) hardening** ([GHSA-j5r9-j75x-wprj](https://github.com/jhlee0409/claude-code-history-viewer/security/advisories/GHSA-j5r9-j75x-wprj)). Upgrade if you run the WebUI.
  - Endpoints that take a session or project path only accept paths under the configured history roots (`~/.claude/projects`, `CLAUDE_CONFIG_DIR`, custom Claude directories, the app archive folder); anything else gets one uniform error. Provider loaders (including Aider and the Cline family) confine path-bearing ids to their own discovery roots. (#617, #620)
  - Project-scoped settings endpoints and the Board's git log only accept project directories recorded in Claude history. In the WebUI, non-Claude providers no longer get git log or project-scoped settings reads. (#618)
  - Custom Claude directories are now server configuration: the WebUI can no longer add, change or remove them. Set them from the desktop app, `CLAUDE_CONFIG_DIR`, or the server's `user-data.json`. (#617)
- **Project settings saves stay inside the project** (desktop and WebUI): a symlinked `.claude` directory or a pre-existing link at the temp-file path is no longer written through. (#618)

### Added
- **Messages panel row kinds:** typed prompts, agent updates, slash commands and injected context get their own icon, and a "Show my prompts only" filter; tool-result rows no longer show as "(user message)". The panel's text filter matches the visible row kind. (#600, #615)
- **Claude Code auto-generated session titles** (`ai-title` records) are used for session names, with the priority custom rename › auto title › legacy summary › first message — in the session list, stats, CLI `--export`, and archives (existing archives update on first open). (#601, #611, #616, #622)

### Fixed
- Codex sessions from models that store reasoning in `content` instead of `summary` (e.g. DeepSeek) now show their reasoning. (#597, #610)
- Task notifications with `killed`, `stopped` or `error` status render as failed instead of "DONE". (#615)
- Refreshing (manual, file watcher, sidechain toggle) keeps the open session and its view in place, including subagent views and sessions beyond the first page of the list; a page loaded during a refresh no longer leaves gaps in the list. (#603, #609, #612, #614, #621)
- Clicking a relative or `file:` link in a transcript no longer navigates the app window away; bare `data:`/`blob:` links are blocked unless they are downloads. (#602, #613)
- Restoring a file from Recent Edits honors `replace_all` edits. (#606)
- Renaming or resetting a session name ends the rewritten JSONL with a newline, so Claude Code's next append isn't glued to the last line. (#607)
- Saving MCP servers refuses to overwrite a config file that fails to parse instead of replacing it with `{}`. (#605)
- Concurrent metadata saves (session/project metadata, settings) no longer lose updates. (#623)
- MCP project entries in `~/.claude.json` are keyed by the canonical project path. (#618)

## [1.29.0] - 2026-09-28

### Added
- **Z Code (Z.ai) provider** — sessions from Z Code's SQLite store (`~/.zcode/cli/db/db.sqlite`, or `ZCODE_HOME`) with titles, tool calls, thinking and token usage, searchable and included in analytics. Brings coverage to 31 assistants. (#573)

### Changed
- **Subagent usage counts toward the session that spawned it.** Under the default *Billing Total* mode, a session's token and cost stats now include the subagent runs it delegated to, and *Conversation Only* still shows the main thread alone. This matches the existing policy that subagent (sidechain) usage is billed usage. (#577)
  - **Claude Code:** transcripts under `<session>/subagents/` are folded into their parent session. In the Token Statistics per-session list, the project summary and session comparison, they no longer appear as separate sessions. Their usage shows in the parent's row, so session counts drop, but project and global totals are unchanged. On a real session with 11 runs, subagents were ~34% of its billed usage. (#594)
  - **Z Code:** subagent runs were previously left out of every stats view. They now count toward their parent session, and toward project and global totals. (#593)
- Redundant Claude predecessor sessions are hidden from the session list when every continuation already contains their history and they have no activity of their own after a branch point. (#572)

### Performance
- **Session lists load much faster on large histories.** The cross-file chain scan skips JSON parsing for transcripts without a `compact_boundary` event, using a memory-mapped prefilter, and runs in parallel. Codex rollouts also load in parallel. Measured on 16k Claude sessions (9.9 GB), the first load dropped from 22 s to 2 s. (#591)

### Internal
- Frontend CI now also runs `vite build`, so bundler and config failures surface on the PR instead of at release time. (#592)

## [1.28.0] - 2026-09-26

### Added
- **Cline's current session store** — recent Cline releases (the VS Code extension included) save sessions under `~/.cline/data/sessions/` instead of the editor's `globalStorage`, so their history was invisible. Those sessions now appear under Cline with titles, full transcripts (thinking, tool calls and results), and token usage and cost in the stats views. (#582, #589)
- **Kilo Code's OpenCode-core store** (`kilo.db`) is read as its own Kilo provider, with live refresh and global stats. Tasks from the older Cline-style Kilo store are still read. (#580)
- **Sessions pane** — from the `lg` breakpoint up, the selected project's sessions open in their own resizable column instead of pushing the other projects out of the sidebar.
- **One row per folder across providers** — a directory used by several tools (Claude Code, Codex, OpenCode, …) is one explorer row, with the other providers shown as chips.
- **Temporary locations group** — projects under OS temp and cache directories collapse into a group instead of crowding the top of the list.
- **Tool calls are summarized in the collapsed row** (command, path, pattern or intent) and expand in one click, including for providers that emit lowercase tool names.
- Cursor Agent sessions show the title set with `/rename` in the CLI. (#571)

### Changed
- **Header:** one segmented view switcher, one refresh button, and the tools moved into the app menu, replacing eleven icon-only buttons.
- Consecutive assistant turns from the same model no longer repeat the role/time/model header on every tool call.
- **Pricing table:** every analytics rate was re-verified against the providers' official pricing pages. Several wrong prices were corrected (GPT-5.6 Sol, Grok Code Fast aliases, MiniMax M3/M2.x, Claude Fable/Mythos 5.1 cache reads, …).
- **Fast / priority tiers are priced.** Retired models keep their last rate and show a "retired / retires {date}" badge with the recommended replacement. The Global Overview adds a "Retiring models" card.
- **The Claude Code transcript-retention setting** (`cleanupPeriodDays`) is now labelled as Claude Code's own setting, and the copy states that this app never deletes sessions. (#587)

### Fixed
- **Output tokens were undercounted by roughly 40%** for Claude Code sessions. A streamed turn is written as several rows with growing `output_tokens`, and only the first row was counted. Each turn now counts its final usage once, in both live and cached stats. Long-context tiers and cache TTL splits stay correct. (#575, #585)
- **Cline, Roo Code and Kilo Code on Windows:** the extensions were never discovered, because no Windows data path was searched. Their project paths also split at the drive-letter colon. Both are fixed. (#582, #586, #588)
- **Transcript retention above 365 days can be set**, as Claude Code's docs recommend (e.g. 3650). A saved value above 365 is no longer shown as 30 days. `0`, which Claude Code rejects, can no longer be written. (#587, #590)
- Plural strings render correctly in every locale ("79 messages", not "79 message").
- User messages are no longer rendered twice for providers that store user turns as content arrays (OpenCode, pi, oh-my-pi). (#567)
- Collapsibles inside one message no longer all toggle together.
- Global search previews show the matched text even when the hit is inside a tool payload.
- Analytics and Global Overview show "All time" when no date filter is set, instead of today's date.
- MCP server, custom directory and WSL failures raise a visible error toast instead of looking like success.
- Light-theme chrome and status colors follow theme tokens, and dark-theme status foregrounds meet contrast.
- KPI cards, Settings Manager and header titles reflow in narrow panes.
- Branched Claude conversations are preserved across session files (#568). Symlinked `.jsonl` files are skipped during cross-file chain scans.
- oh-my-pi sessions parse with the current schema.
- The search worker bundles on macOS x86_64 builds. (#579)

### Internal
- CI's frontend suite runs again: a transitive `nwsapi` bump had made a Radix dropdown test time out on every run since 2026-09-01. (#584)
- `scripts/check-model-pricing.mjs` and a weekly `pricing-watch` workflow flag pricing drift for maintainer review.

## [1.27.0] - 2026-09-01

Minor release: Antigravity desktop sessions have titles and a conversation again, and live refresh works for database-backed providers.

### Added
- **Antigravity desktop sessions now show their real title, step count and last agent message** — the desktop app encrypts its transcripts (`~/.gemini/antigravity/conversations/<uuid>.pb`, byte entropy 8.00/8.00 with no container magic), so the only thing the rpc-cache scan could surface was token counters. Sessions listed as a wall of UUIDs with `0 steps` and opened to a blank conversation. Antigravity also keeps a plaintext mirror of the same sessions in its editor storage, and that is now read: the human title, the true step count, created/updated timestamps, the workspace folder and git remote, and a snapshot of the most recent steps — including the last message the agent sent you and the task it was working on. A session that used to render as `a19930c6-… (0 calls · 0 steps · …)` now reads `Fixing Step Sync Interval (0 calls · 18 steps · …)`. Note the limits: that store keeps only the newest steps, so what you get is the tail of the conversation, not the full history, and a session it holds only metadata for still shows no messages. The rest stays unreadable for as long as Antigravity encrypts it. (#564) — reported by @Bloodborne

### Fixed
- **Live refresh never fired for OpenCode** — OpenCode keeps sessions in SQLite, so a database write cannot be attributed to one project or session and the watcher broadcasts `opencode://*`, meaning "refresh all OpenCode data". The frontend compared that against the selected project and session for exact equality, matched nothing, and dropped every event. Neither the open conversation nor the session list updated while a session was being written to; the header refresh button was the only way to see new messages. Wildcards now resolve against the current selection, and the existing debounce, quiet-period and near-bottom deferral still apply, so a streaming session does not thrash. Provider-agnostic, so any future database-backed provider gets it too. (#566) — reported with a full source diagnosis by @GoldenStain
- **Subagents opened empty for every non-Claude provider** — clicking a subagent or parallel-task chip built a session for the subagent file without carrying the provider over, so the request went out as Claude, looked for the file under the Claude directory, and came back with nothing. (#565) — fixed by @1bosh

### Internal
- Dependencies updated to clear every `pnpm audit` advisory, including rollup's path traversal in output filename generation (CVE-2026-27606, rollup < 4.59.0 → 4.63.1) plus vite 7.3.6, vitest 4.1.11 and the postcss, nanoid, brace-expansion, minimatch, picomatch, js-yaml, flatted, form-data, ws, yaml, ajv, diff and @babel/core chains. (#563) — reported by @begininvoke
- Removed the conversation `.pb` tool-name scan. It byte-scraped encrypted data for overlay phrases, so it could only ever return nothing while implying the transcript was readable — which made the empty Antigravity conversation view look like a parsing bug. The log-based parser, which has a documented plaintext format, is unchanged. (#564)

### Breaking
- None.

## [1.26.3] - 2026-08-29

Patch release: restore is authorised by what the project actually edited.

### Changed
- **Restore now checks the project's edit history instead of the bind address** — restoring a file used to be permitted outright when the server was on loopback *and* authenticated, and otherwise held to the export allowlist, which does not cover project directories. The socket is no longer part of the decision. The only paths restore will write are ones the project's session logs record as edit targets, which is the same set the panel shows you. A project you happened to start Claude in from your home directory therefore grants nothing extra — only the files Claude actually edited there. (#525, #562)

### Breaking
- **`POST /api/restore_file` requires `projectPath`.** Only affects scripts calling the WebUI HTTP API directly; the app and the WebUI frontend pass it themselves. Requests without it are refused, as are paths the named project has no recorded edit for. Add `"projectPath"` — and `"sessionFilePath"` if you want the check narrowed to one session — alongside `filePath` and `content`.

## [1.26.2] - 2026-08-29

Patch release: database-backed providers work again over `--serve`.

### Fixed
- **`--serve` rejected every session that is not a file** — providers that keep sessions in a database rather than on disk identify them with a URI (`opencode://…`, `zed://…`, `forgecode-db://…`, and fourteen more). The WebUI path guard treated those as filesystem paths, failed to resolve a parent directory that does not exist, and answered `Invalid path`. That broke five endpoints for every such provider: the SubAgent panel, session delete, session rename, resetting a native name, and — with some irony — renaming an OpenCode session title. Desktop was unaffected, which is why it went unnoticed. (#560, #561) — reported with a full source diagnosis by @GoldenStain
- **OpenCode subagents never appeared** — OpenCode has no sidechain files; a Task run is a child row in its `session` table. The SubAgent panel scanned the parent's directory for `agent-*.jsonl`, found nothing, and showed an error. It now reads child sessions from the database, and clicking one opens it. (#560, #561)

### Internal
- The Rust suite passes on Windows for the first time and now gates CI, both feature sets. It was 41 failures when the platform was added in #539 — including a lib test binary that had stopped compiling there entirely, so the platform had no coverage at all and nothing said so. (#540, #541, #548, #551, #559)

### Breaking
- None.

## [1.26.1] - 2026-08-28

Patch release: correctness fixes for message ordering, Windows project paths, and the Recent Edits dock.

### Fixed
- **Messages could appear out of order, and older ones appear lost** — opening a session that is only partially loaded sorted the visible window by tree position rather than by time, so a reply could render above the message it answered. Worst observed case put a message twelve days out of place, and the very oldest turns looked absent until the rest of the session loaded. The window is now ordered chronologically. (#535, #542)
- **Windows: project paths shown as their raw storage folder** — the folder-name decoder could not run on Windows at all. Its marker was the literal `.claude/projects/`, which never matches a `…\.claude\projects\…` path; it required a leading dash, which a drive-lettered name does not have; and it rooted every candidate at `/`. With all three, a project whose `sessions-index.json` was missing or stale surfaced as `…\projects\D--OneDrive---…`, and a project that had been moved kept showing its old path. (#548, #549)
- **Recent Edits dock showing stale rows** — deselecting and quickly reselecting the same project produced two requests carrying the same key, and the in-flight guard compared keys for equality, so the first response landed on top of the second. (#538, #543)
- **Recent Edits dock closing on deselect** — clicking the already-selected project in the tree collapsed it, and the dock was gated on a project being selected, so the whole panel unmounted. It is a workspace fixture and now stays put. (#534, #533) — thanks @jprisant

### Breaking
- None.

## [1.26.0] - 2026-08-27

Feature and fix release: Kimi Code sessions, a dockable Recent Edits panel, and a round of correctness work on the file watcher, WebUI file writes, and async runtime behaviour.

### Added
- **Kimi Code sessions** — `~/.kimi-code` sessions are read alongside the legacy kimi-cli store, under the same **Kimi** provider. The per-agent wire journal is replayed and folded (deferred messages, interrupted tool calls, undo anchors, compaction and clear), workspaces are grouped from `workspaces.json`, and VS Code sessions are tagged so the existing source filters apply. `KIMI_CODE_HOME` overrides the root. (#513, #524)
- **Dockable Recent Edits panel** — Recent Edits can sit beside the transcript as a resizable panel instead of taking the whole content area, with a compact row density, a session/project scope toggle, per-file or per-edit grouping, and a missing-on-disk filter. Restoring a file now previews what it will overwrite. (#515)

### Fixed
- **A session being written to no longer closes itself** — any write to an open session's `.jsonl` dropped the app back to the "select a session" empty state, making it impossible to watch a live session. The watcher's project reload also no longer blanks the sidebar on every tick. (#527, #531)
- **WebUI file restore is no longer unrestricted** — over `--serve`, `restore_file` wrote anywhere the process could reach while `read_text_file` beside it enforced an allowlist. Writes now require the allowlist unless the server is both bound to loopback and authenticated. (#520)
- **Recent Edits refetched on every visit** — the fetch cache compared two values that can never be equal, so opening the view re-walked and re-parsed every session file in the project. The cache is now keyed on the requested project, invalidated when the watcher reports a change, and its pagination cursor is replaced together with its rows. (#514, #517, #522)
- **Project tree icons vanishing** — rapidly toggling the provider filter chips dropped chevron and folder icons from some rows under WebKit. (#512)
- **Dangling skip links** — "skip to message navigator" stayed in the tab order pointing at a missing target outside the transcript view, and "skip to project explorer" did the same on mobile with the drawer closed. (#530)
- **Star history chart** in every README language. (#504)

### Performance
- **Heavy reads no longer block the async runtime** — `scan_projects`, `load_project_sessions`, `load_project_sessions_page`, `search_messages` and `get_recent_edits` did entirely synchronous work inside `async fn`, holding the runtime for the length of a scan. They now run on the blocking pool. (#528)

### Breaking
- None.

## [1.25.0] - 2026-08-19

Feature and fix release: LaTeX math in transcripts, more useful Codex global search, and a Linux WebKit crash workaround for non-AppImage builds.

### Added
- **KaTeX math rendering** — `$…$` / `$$…$$` in assistant markdown now render as formulas across message views. (#499)

### Fixed
- **Codex global search ranking** — conversation prompts and replies stay above tool-only matches; JSON-escaped query text is still found. (#506)
- **Linux WebKit DMA-BUF crash** — `WEBKIT_DISABLE_DMABUF_RENDERER=1` is set for all Linux launches when unset, not only AppImage. User override is preserved. (#503)

### Breaking
- None.

## [1.24.1] - 2026-08-16

Patch release: resolves the Rust dependency security audit failure after v1.24.0.

### Fixed
- Updated `tauri-plugin-log` to remove the vulnerable `rkyv 0.7.46` transitive dependency.

## [1.24.0] - 2026-08-16

Feature and fix release: model-aware analytics, corrected token accounting, and more compact window layouts.

### Added
- **Model-aware cost analytics** — model usage, context tiers, cache TTLs, service tiers, provider-reported costs, and separately reported reasoning tokens are represented in project and global statistics.
- **Reasoning-token distribution** — reasoning usage is shown separately in token analytics while remaining included in applicable cost estimates.

### Changed
- **Compact desktop layouts** — the main window can shrink to 380×400 for side-by-side use when the sidebar and navigator are collapsed.
- **Pricing status clarity** — known prices, source-reported costs, unknown models, and subscription/proxy usage are distinguished instead of being presented as one fallback estimate.

### Fixed
- Duplicate token and cost counting across repeated provider usage records.
- Missing cache, reasoning, and cost fields in provider histories, including OpenCode and Gemini-compatible payloads.
- Unknown or unsupported models no longer receive invented token-price estimates.

### Breaking
- None.

## [1.23.0] - 2026-08-16

Feature and fix release: broader provider coverage, deep links, session continuity, and safer project/search workflows.

### Added
- **Cross-file Claude session continuations** — related transcript files are merged into one browsable conversation.
- **Grok CLI support** — browse Grok CLI conversations and attribute their model usage in analytics.
- **Cursor global statistics** — Cursor usage now participates in global analytics.
- **WebUI session and message deep links** — share or restore a direct link to a conversation and message.

### Changed
- **Global search navigation** — selecting a result now expands and selects the owning project/session in the sidebar.
- **Unavailable worktree history** — conversations remain visible and searchable after their last-known worktree is removed, while invalid resume actions are disabled.
- **Windows resume commands** — generated commands work from both CMD and PowerShell.
- **Startup provider discovery** — WSL-only and provider-specific scans avoid unnecessary native Claude assumptions.

### Fixed
- Codex-only global search now works when no Claude data directory exists.
- Windows Claude session rename validation accepts extended-length representations of the default Claude path.
- Pi, oh-my-pi, and Gemini usage is routed correctly through token statistics.

### Breaking
- None.

## [1.22.0] - 2026-07-18

Feature release: multi-session terminal resume, a full Recent Edits diff view, richer in-session search, and two new/expanded providers (Antigravity CLI, VS Code legacy sessions).

### Added
- **Resume multiple sessions in a terminal** — multi-select sessions and open each in a new terminal window; desktop-only (hidden in WebUI `--serve` mode) with a whitelisted, per-OS terminal launcher. (#463, closes #462)
- **Recent Edits diff view** — expand a file edit into a full added/removed diff, with clickable +N/−N stats to jump straight to added or removed lines. (#473)
- **"Reveal in folder" for edited files** — open the containing folder from a Recent Edits row (Finder/Explorer/file manager); shown only for real absolute paths in the desktop app. (#475)
- **Antigravity CLI provider** — reads Google's `~/.gemini/antigravity-cli/` conversation store (history index + per-session transcripts), following its move away from the legacy `gemini-cli`. (#470, closes #452)
- **Structured AskUserQuestion rendering** — the tool now renders CLI-style (question, header, and each option's label/description, single/multi-select) instead of raw JSON. (#481)

### Fixed
- **In-session search misses inside collapsed tool cards** — a match inside a collapsed tool block (e.g. AskUserQuestion) now auto-expands and highlights the matched text, and navigating between occurrences scrolls straight to the match instead of double-scrolling through the message. (#481, #429)
- **Cursor Agent CLI transcript rendering** — strip the `<user_query>`/`<context>` XML envelope from prompts, hide fully-`[REDACTED]` messages (keeping partially-redacted ones), and surface `tool_result` / `command_output` (shell) output that was previously missing. (#482, closes #472)
- **Session rename under symlinked project dirs** — renaming works for sessions in depth-1 symlinked project directories and registered custom Claude directories, with a hardened path validator. (#478)
- **Renames reflected in `claude -r`** — a custom-title event is written so Claude Code 2.x shows renamed sessions on resume. (#477)
- **VS Code legacy sessions** — read legacy `.json` chat sessions and multi-root workspaces. (#469)
- **Folder selector layout** — a long path no longer distorts the folder-select dialog width. (#479)

## [1.21.0] - 2026-07-12

Performance release: a full data-scaling pass for large histories — paginated message loading, cached analytics, and self-validating search caches — plus session multi-select with mass delete.

### Added
- **Session multi-select with mass delete** — Finder-style selection (Shift range, Cmd/Ctrl toggle) with a selection bar for copying session IDs and deleting in bulk; providers that don't support deletion are skipped with a notice. (#456)
- **"Load & select all" for paginated session lists** — select-all now shows exactly how many loaded sessions it covers, warns when more sessions exist on disk than are loaded, and can page in the rest before selecting. (#459)
- **Vibe image attachments** render in session transcripts.
- **Codex zstd-compressed rollouts** (`.jsonl.zst`) are discovered and parsed.

### Performance
- **Messages load in pages** — opening a session fetches the newest ~200 messages instead of the whole transcript (a 47k-message session no longer stalls the app). Scrolling up loads earlier pages with a stable viewport; deep links and search jumps extend the window automatically; export and in-session search still cover the complete conversation. (#458)
- **Project session lists load in pages** with an explicit "load more" control. (#381)
- **Analytics statistics are cached per file** — the global/project dashboards re-parse only files that actually changed instead of the entire corpus on every open and date-filter change, with byte-identical results. (#464)
- **Search results stay cached while sessions are being written** — the search cache validates each file's size/mtime at serve time instead of evicting everything on any file change; filter and limit changes reuse cached matches with zero re-scans. (#467)
- **Global-search result clicks resolve directly** — the clicked result's project is tried first (one request in the common case) and any fallback sweep runs in parallel batches with cancellation, replacing the serial all-projects scan. (#466)
- **The project sidebar stays responsive with large project counts** — search filtering is deferred off the keystroke path and collapsed rows skip offscreen rendering. (#460)
- **Huge tool outputs no longer freeze the viewer** — syntax highlighting is skipped above 50k characters and very large text/JSON blocks render a preview with an explicit "show all". (#461)
- **VS Code-family workspace scans run in parallel** (Cursor, VS Code, Trae, Cline, Crush) on a bounded pool, so locked workspace databases no longer stack 5-second waits serially at startup. (#468)

### Fixed
- **WebUI `--serve` mode**: `detect_claude_config_dir` was missing from the server router — `CLAUDE_CONFIG_DIR` auto-detection silently failed and every session logged a 405 console error. (#465)
- The multi-select session checkbox is keyboard-operable (a11y).
- Codex rollouts without a `session_meta` are identified via `turn_context` cwd and filename id.

## [1.20.0] - 2026-07-12

Feature release: Mistral Vibe provider support (now 28 supported assistants) plus analytics and live-refresh fixes.

### Added
- **Mistral Vibe provider support** — sessions from `~/.vibe/logs/session/` (`meta.json` + `messages.jsonl`, OpenAI-style transcripts with reasoning and tool calls), honoring `$VIBE_HOME`. Implementation verified against the upstream `mistralai/mistral-vibe` source during review. (#438, closes #427)

### Changed
- **Analytics model pricing updated** for the latest Anthropic (Fable 5, Opus 4.8, Sonnet 5) and OpenAI (GPT-5.6 family) models; OpenAI entries keep zero cache-write cost per provider billing. (#457)
- Translated READMEs list all 28 providers (they were missing the Pi/oh-my-pi rows added in 1.19.0).

### Fixed
- **Pi and oh-my-pi sessions live-refresh again** — file-change events under `~/.pi/agent/sessions` and `~/.omp/agent/sessions` were watched but never mapped to a project/session, so the UI ignored them.

## [1.19.0] - 2026-07-12

Feature release: two new providers (now 27 supported assistants), Claude Code Workflow rendering, and a cross-provider parallel-task filter.

### Added
- **Pi and oh-my-pi provider support** — sessions from `~/.pi/agent/sessions` and `~/.omp/agent/sessions`, parsed by one shared store-parameterized core. (#445, closes #359, #279)
- **Claude Code Workflow rendering** — `Workflow` tool calls now render a dedicated card (workflow name, status, run id, collapsible script and result) with the run's agent transcripts listed and navigable in the center panel; workflow sub-agents also appear in the SubAgent panel. (#449)
- **Parallel Tasks filter** — provider-neutral classification of multi-agent history (Claude task groups, Codex `spawn_agent` collaboration, Gemini CLI / Qwen Code agents, OpenCode) with a filter-toolbar toggle and a right-side navigator control. (#446)
- **Global conversation refresh** button in the header — rescans all projects, reloads the current selection when still present, and clears stale selections. (#439)

### Fixed
- **Project tree session counts match the opened session list** — `scan_projects` counts only top-level session files, excluding sidechain/subagent transcripts nested under the session directory. (#450)
- **Forked Codex sessions (`codex fork`) now list under the right project** — the first `session_meta` identifies the file; the source session's replayed meta no longer misfiles the session or re-tags its messages. (#451)
- **Font-size setting now applies to AI tool/thinking boxes and assistant markdown** — the `!important` prose override and hardcoded code-block sizes are scale-aware. (#440, #441, #443)
- **In-session search matches tool arguments** — `tool_use.input` is now indexed. (#437)
- **Vite dev server no longer crashes on Windows** trying to watch locked binaries under `src-tauri/target/`. (#442)

### Changed
- Translated READMEs (한국어, 日本語, 简体中文, 繁體中文) synced to the current English README after five stale releases.

## [1.18.0] - 2026-06-30

Feature and fix release: search/sidebar usability improvements plus a significant startup-performance fix.

### Added
- **Global search results now show which conversation each match belongs to**, so you can tell apart matches that share the same text across sessions. (#426)
- **Collapsible provider-filter panel in the sidebar**, reclaiming vertical space for the session list on narrow sidebars; the collapsed header still surfaces the active filter summary and count. (#431)

### Changed
- **Project identity prefers the verifiable on-disk folder name over a stale `cwd`** embedded in old transcripts, so projects that moved or were recorded by a subagent group correctly. Existing projects may show a corrected display name after the first scan. (#419)

### Performance
- **Startup no longer stalls for tens of seconds.** Provider scanners now run concurrently instead of sequentially, so a locked SQLite database (from a tool running alongside the viewer) no longer stacks its timeout against the others — the worst case drops from a sum of timeouts to a single overlapped wait. (#436, #434)

### Fixed
- **Exporting a subagent session now includes its messages** instead of producing an empty file. The sidechain filter is only applied to parent-session exports now. (#435, #433)
- **OpenCode global sessions are split by directory** into separate virtual projects, and sessions with an empty `directory` value now load correctly (scan and load hash the same raw value). (#432)
- **OpenCode session cache is bounded** (LRU, 10k entries) to prevent unbounded memory growth from the file watcher. (#428)
- **Cline-family truncation is char-safe** and Roo/Kilo summary labels render correctly. (#425)

## [1.17.1] - 2026-06-23

Patch release fixing conversation loading for several assistants added in 1.17.0.

### Fixed
- **Kilo Code conversations now load.** The task index is read from VS Code's `globalState` (the global `state.vscdb`, keyed by extension id) where Kilo actually stores it — previously only the on-disk index files (`state/taskHistory.json` / `tasks/_index.json`) that Kilo never writes were checked, so Kilo always showed zero sessions. (#422)
- **Roo Code projects now group by workspace.** Roo (and Kilo) name the working-directory field `workspace`, not Cline's `cwdOnTaskInitialization`, so every conversation previously collapsed into a single "unknown" project. (#422)
- **Zed tool results render as readable text** instead of raw tagged JSON. Zed stores a tool result's content as `Vec<LanguageModelToolResultContent>` (e.g. `[{"Text":"…"}]`); it is now unwrapped to its text (images become an `[image]` placeholder) rather than shown verbatim. (#423)
- **Zed is now detected on Linux and Windows.** The threads database is read from Zed's real per-OS location — lowercase `~/.local/share/zed` on Linux and `%LOCALAPPDATA%\Zed` on Windows (it was looking under `Zed` / `%APPDATA%`). macOS was already correct. (#424)
- **Zed no longer errors on older thread databases.** Project/session queries adapt to the columns actually present (`folder_paths` / `created_at` are absent on older schemas), so threads from older Zed versions load instead of failing the whole provider. (#424)

## [1.17.0] - 2026-06-22

### Added
- **Eleven new read-only providers**, expanding coverage from 14 to ~25 AI coding assistants:
  - **Continue.dev** (`~/.continue/sessions/*.json`, grouped by `workspaceDirectory`; honors `CONTINUE_GLOBAL_DIR`) and its fork **PearAI** (`~/.pearai/sessions`), sharing a parameterized Continue-family core. (#416)
  - **Kilo Code** — folded into the Cline-family reader (`kilocode.kilo-code` globalStorage; per-task files byte-identical to Cline/Roo). (#416)
  - **Goose** (`<data-dir>/goose/sessions/sessions.db`, SQLite), **Crush** (per-project `./.crush/crush.db`, discovered by scanning common code roots), and **llm** (Simon Willison's `io.datasette.llm/logs.db`, with token counts). (#416)
  - **Amazon Q Developer CLI** (`amazon-q/data.sqlite3` `conversations`), sharing `ConversationState` parsing with the Kiro CLI provider. (#417)
  - **Open Interpreter** (`~/.openinterpreter/sessions/**` — Codex-format rollouts, reusing the Codex parser; `INTERPRETER_HOME` override). (#418)
  - **Qwen Code** (`~/.qwen/projects/<cwd>/chats/*.jsonl`). (#418)
  - **Zed** (Agent Panel threads in `…/Zed/threads/threads.db` — SQLite + Zstd-compressed JSON). (#418)
  - **OpenHands** (classic `~/.openhands/sessions/<id>/events/*.json`). (#418)
  - **Trae** (per-workspace `state.vscdb` icube chat — reverse-engineered, provisional). (#418)

### Fixed
- Kiro CLI database path on Windows now resolves via `data_local_dir()` (`%LOCALAPPDATA%`) instead of the incorrect `AppData\Roaming`. (#417)

## [1.16.0] - 2026-06-21

### Added
- **GitHub Copilot providers** — read-only browsing of GitHub Copilot CLI (`~/.copilot/session-state/<id>/events.jsonl`, tool calls paired via `toolCallId`, resume via `copilot --resume=<id>`), Copilot Desktop (same on-disk format, differentiated via `workspace.yaml::client_name`), and VS Code Copilot Chat (`workspaceStorage/.../chatSessions/*.jsonl` replayed as a `kind:0` snapshot + `kind:1`/`kind:2` patch log; detects Code/Insiders/VSCodium). All three participate in WSL scanning and global search. (#415, rebase of #350)
- **Headless session export** — new `--export <session-id|/abs/path.jsonl> [--format html|json] [--output <file>]` flag renders a report and exits without launching the GUI, for SSH/CI use. HTML output is a Rust port of the in-app exporter (markdown via `comrak`); session ids resolve under `~/.claude/projects` (unambiguous prefix accepted) and the file is written atomically. (#413)
- **Most Used Skills / Most Used Subagents analytics** — tool-usage stats now break Claude `Skill` and `Agent` calls out into dedicated sections keyed by `input.skill` / `input.subagent_type`, at both project and global scope; sections are hidden when empty so non-Claude providers are unaffected. (#414)
- **One-click Full Backup** — an Archive Manager "Full Backup" card copies every session from all Claude Code projects into per-project archives in a single action (with an "Include subagent transcripts" toggle), so history survives Claude Code's automatic cleanup. (#411)

### Fixed
- The font-size setting now applies to the whole app, not just the left panel: ~256 hardcoded `text-[Npx]` classes (and the `prose-xs` markdown variant) were made reactive to the setting, so the message viewer, analytics, session board, and settings dialogs scale together. Pixel-exact at the default scale. (#412)
- Session delete now falls back to a permanent delete when the system trash is unavailable (Windows Recycle Bin disabled, network drives, locked files) instead of surfacing an opaque failure; the delete-confirmation copy reflects this across all 5 locales. (#410)
- Codex session delete removes the orphaned `threads` row left in `state_5.sqlite` by a prior native rename — best-effort, never blocking the delete. (#409)

### New Contributors
- @theontho (#350 → #415)

## [1.15.0] - 2026-06-21

### Added
- **Three new read-only providers**: **Cursor Agent** (`~/.cursor/projects/.../agent-transcripts`, distinct from the Cursor IDE source) (#304, #397), **Kimi CLI** (`~/.kimi` sessions, `kimi -r` resume) (#349), and **Kiro CLI** (SQLite-backed `kiro-cli/data.sqlite3`) (#324).
- **Codex native rename & delete**: rename writes `threads.title` in `state_5.sqlite` (the resume-picker-visible name) while the rollout transcript stays immutable; honors `CODEX_HOME` for both `sessions` and `archived_sessions`; a new in-app delete confirmation dialog replaces the OS-native prompt. (#373)

### Changed
- Codex project-list scans now mmap + memchr-scan only the `session_meta` line instead of fully parsing every rollout, and each provider scans independently so a slow provider no longer blocks fast ones from appearing. (#370)
- In-session search indexing moved to a Web Worker (FlexSearch) so indexing a large session no longer blocks the UI. (#352)
- Claude project name and the `claude --resume` working directory are now resolved from session JSONL metadata instead of the lossy storage-dir encoding. `CACHE_VERSION` bumped to 10 (one-time transparent re-scan on first launch). (#369)

### Fixed
- Removed blank gaps in the virtualized message history and stopped the first rows rendering under the sticky header, while preserving the subagent-crash (#334) and sidechain (#389) handling. (#371)
- Kimi watcher auto-refresh on macOS: canonicalize the event path before base-path matching (`/var` → `/private/var` symlink). (#407)
- Cursor scan no longer panics on multibyte/percent workspace-folder names. (#398)
- Claude native rename uses the correct event format and preserves the first user prompt on title reset. (#368)
- Improved long project-path labels in the project tree. (#354)

### Internal
- Added a frontend CI gate (tsc / eslint / vitest / i18n) on pull requests. (#406)

## [1.14.1] - 2026-06-20

### Fixed
- Global search now matches tool-result content, not just message text. (#394)
- Recognize the `/branch` custom title as a session-rename source. (#395)
- Detect and parse Gemini CLI `.jsonl` sessions. (#348)
- Show the conversation when navigating from a global-search hit. (#390)
- Project-list scrollbar now reaches the bottom (`min-h-0`). (#101)

## [1.14.0] - 2026-06-17

### Added
- **CodeBuddy Code provider** — browse CodeBuddy conversation history alongside the other assistants. (#353)
- **WebUI account login** for `--serve` mode: optional Argon2id account auth + server-side sessions + CSRF, a read-only mode, and base-path support for reverse-proxy hosting. (#384)
- Render advisor tool results instead of the unknown-type fallback. (#380, #386)

### Changed
- Role and content-type message filters now persist across session switches and app restarts. (#363)

### Fixed
- Estimate full height for subagent rows to prevent the React #185 crash when opening large subagent sessions. (#334)
- Map subagent clicks via `meta.json` `toolUseId` for multi-subagent sessions. (#288)
- Include custom Claude directories in the global stats summary. (#362)
- Accept sessions under a symlinked `~/.claude` allowlist root. (#355)
- Configure ibus/fcitx IME env on Linux startup so CJK input works in the search box. (#360)
- Stop a WebUI watcher refresh loop. (#367)
- WSL chat history no longer ignored in project list / global search for Claude-only users. (#347)
- Use the OverlayScrollbars `initialized` event instead of polling. (#351)

## [1.13.0] - 2026-05-25

### Added
- **macOS Custom Overlay Title Bar**: Draggable header with `data-tauri-drag-region`; eliminates the legacy macOS title bar so the app uses screen space more consistently. Linux/Windows behavior unchanged. (#337)
- **Session Source Filter**: Reads the top-level `entrypoint` field (`cli`, `claude-vscode`, `claude-desktop`) in Claude Code JSONL records and exposes a filter to separate sessions by where they were created. Cache version bumped to invalidate stale snapshots. (#330)
- **Codex Resume Command**: Right-click "Copy Resume Command" now supports Codex sessions and prefixes the copied command with `cd '<cwd>' && ` so paste-and-run lands in the session's original directory. SessionId is regex-validated before shell interpolation. (#302)

### Changed
- Sidebar resizable panel `maxWidth` raised from 480 → 800 to fit long project names; deep-path slug parsing delegates to the existing filesystem-check decoder. (#329)
- macOS updater falls back to a native OS-level relaunch (`open -n`) when Tauri v2's `relaunch()` throws on macOS; Windows uses PowerShell `Wait-Process` + `Start-Process` (avoids `cmd /C "start"` `%` corruption); Linux uses `setsid`. All paths use parent-PID polling instead of fixed sleeps. (#325, closes #287)

### Fixed
- **Pricing accuracy**:
  - `claude-opus-4-7` was billed at deprecated Opus 4 rates ($15/$75) via `includes()` match-order — added explicit entry at correct rates ($5/$25/$6.25/$0.50). Prevents 3× overcharge. (#335)
  - Added `gpt-5.4`/`gpt-5.5` pricing rows and refactored Codex token extraction to return `(input, output, cached)` so `non_cached_input = delta_input − delta_cached` splits the two billing tiers correctly. (#336)
- WSL settings no longer crash when partial settings omit `excludedDistros`; defaults-first spread keeps the toggle working. (#309)
- Session delete failures now surface the backend error in the toast description with the session id, so reporters can diagnose. (#310)
- WebUI mode: `get_session_subagents` registered on the Axum router; closes a Tauri↔Axum parity gap (#294). (#311)
- ForgeCode: stricter virtual-path allowlist, env-guarded `FORGE_CONFIG` tests, archive/rename dialog polish. (#312)
- Antigravity stats correctness: 7 follow-ups across stats aggregation, symlink guards on rpc-cache reads, filesystem-only brain session inclusion, refusing to guess root when marker absent, date-filtered tool usage, rpc-cache fallback for usage records, canonicalised `session_path` validation. (#313, #314, #315, #316, #317, #318, #320)
- Codex session summary picker now skips the auto-injected `<environment_context>` so the displayed summary reflects the actual first user message. (#322)
- Global stats aggregate `token_distribution.reasoning` correctly across providers. (#323)

### Internal
- Tauri 2.10.1 → 2.11.2 (+ plugin patches); JS/Rust version alignment preserved.
- `tauriConfig.test.ts` realigned for the new "empty window[0].title, productName as CFBundleName" design.
- Codex `and_then(|v| v.as_u64())` → `and_then(Value::as_u64)` for Rust 1.95 `clippy::redundant-closure-for-method-calls`.

### New Contributors
- @ypoet (#302)
- @xxmy7 (#335, #336)
- @SoraDaibu (#325)
- @ggvswild (#330)
- @mohammedi-haroune (#337)

## [1.12.0] - 2026-05-07

### Added
- **Antigravity Provider**: Sessions loaded through the standard provider pipeline with full project/session views, token stats, analytics, and global search — no separate UI mode (#291)
- **ForgeCode Provider**: SQLite-backed reader for `~/.forge/.forge.db` with multi-provider plumbing for scan, sessions, messages, search, stats, and archive (#295)
- **External Session Launching**: New `--session <uuid-or-prefix>` CLI flag (#261), with single-instance enforcement plus macOS Apple Events for re-invocation (#274), Stage B prefix resolvers and a session picker modal for ambiguous input (#270, #272)
- **Show Sub-agent Messages Toggle**: Header settings dropdown now exposes the existing `excludeSidechain` filter so users can collapse sub-agent clutter without DevTools (#299, addresses #282)
- **Symlink Following at Depth 1**: `scan_projects` follows directory symlinks one level deep with deduplication and tests (#277, #281)

### Changed
- Render context menus in a portal so they anchor precisely to the cursor (#268)
- Clamp context menus to panel bounds and close on outside scroll (#278)
- Apply custom Claude directory selection instantly without restart (#255)
- Bump session list fixed row height to fit 2-line wrapped names (#298)
- Multi-pass scroll to correct TOC click landing position (#303)
- Unified argv parser shared between desktop and `cchv-server` (#271)

### Fixed
- Resolve infinite loading and rendering issues for sub-agent sessions (#258, #264)
- Fall back to estimated cost when `costUSD` is absent in message metadata (#301)
- Boot correctly for setups without `~/.claude` (other-provider-only configurations) (#300)
- Bound graceful shutdown so `cchv-server` exits on Ctrl+C (#297)
- Preserve bubble timestamps in search results (#273)
- Dedupe token usage across split assistant turn rows (#283, #289)

### Internal
- Align `@tauri-apps/api`, `plugin-dialog`, `plugin-updater` JS packages with their Rust crates (`tauri-action` enforces version match)
- Replace `sort_by` + `Reverse` comparator with idiomatic `sort_by_key` (#275)

### New Contributors
- @BenCello (#277)
- @djdarcy (#261)
- @greenbritainclub-ux (#268)
- @isimple4 (#273)

## [1.11.0] - 2026-04-12

### Added
- **Auto-refresh Sessions**: Session list auto-refreshes when underlying files change; auto-scroll to bottom on new messages (#242)
- **Project Panel Search & Horizontal Scrollbar**: Search box plus horizontal scrollbar for long project names (#248)
- **Session Right-click Context Menu**: Copy session ID, resume command, file path; delete session; show JSONL file; native rename with search integration (#251)
- **Sub-agent Conversation History**: View sub-agent (sidechain) conversation history (#252)
- **Custom Claude Config Directories**: Support directories outside `~/.claude` for users with non-default configurations (#254)

### Fixed
- WSL scan toggle not working (#247)
- Docker proxy support and missing runtime libraries for `webui-server` mode (#243)

### New Contributors
- @freekingxx (#243)

## [1.10.0] - 2026-04-10

### Added
- **Monthly Calendar Heatmap**: Activity heatmap split into monthly calendar blocks for clearer visualization (#231)
- **Delete Session**: Move sessions to trash from context menu (#229)
- **Show JSONL File**: Open JSONL file in system file explorer from session context menu (#228)
- **Copy Path**: Copy project path from project context menu (#224)
- **Date Filter for Global Stats**: DatePickerHeader added to GlobalStatsView for date range filtering (#225)
- **Windows Portable Build**: Portable `.zip` distribution added to release artifacts alongside `.exe` installer (#232)
- **OpenCode Step Renderer**: Render OpenCode step-finish events as meaningful step cards (#223)
- **Per-tool Unified Cards**: Split UnifiedToolExecutionRenderer into dedicated cards (Bash, Read, Edit, Glob, Grep, Write, WebFetch, WebSearch, Agent)

### Fixed
- Session ID, resume command, and file path copy failures (#244)
- Codex messages shown twice due to missing deduplication (#227)
- Windows absolute path validation in revealInFinder (#230)
- Docker runtime and remote build issues (libgtk-3-0, corepack, MSRV) (#230)

## [1.6.0] - 2026-03-08

### Added
- **WebUI Server Mode**: Run as a standalone web server with `--serve` flag for remote/headless access
  - Bearer token authentication for secure access
  - SSE real-time file watcher for live session updates
  - Single-binary deployment with embedded frontend via rust-embed
  - Docker and docker-compose support
  - Homebrew formula (`cchv-server`) with auto-update CI
  - Comprehensive server guides (EN + KO)
- **Screenshot Capture**: Long screenshot with range selection, preview modal, and explorer-style multi-selection
- **Archive Management**: Create, browse, rename, delete, and export session archives
  - Name-based archive IDs (e.g., `My-Project_3f8a1b2c`) replacing UUID-only format
  - Per-session and per-subagent inline export buttons
  - Automatic legacy UUID directory migration
- **Accessibility**: Keyboard navigation, screen reader support, and readability improvements across the app
- **Mobile UI**: Comprehensive 390px viewport support with bottom tab bar and responsive layouts
- **External Links**: All links now open in the system default browser instead of WebView (#165)
- **Platform Detection**: `PlatformCapabilities` context for centralized Tauri/WebUI runtime detection

### Changed
- Split `App.tsx` into modular architecture (`AppLayout`, `useAppInitialization`, `useAppKeyboard`)
- Extract shared `Markdown` component with unified remark/rehype config
- Decompose `SessionItem` into sub-components (`SessionHeader`, `SessionMeta`, `SessionNameEditor`)
- Split `useAnalytics` hook into focused modules (`useAnalyticsAutoLoad`, `useAnalyticsComputed`, `useAnalyticsNavigation`)
- Split Vite bundle chunks to eliminate 1.28MB index warning
- Remove markdown export format from archive, keep JSON only

### Fixed
- Multi-byte string panic when slicing token preview in Rust backend
- Focus ring outlines removed from all UI components
- ANSI text rendering applied to all terminal output paths
- Consistent markdown rendering across all content renderers
- Updater UX improved with manual restart fallback state
- Capture font readiness wait with proper timeout
- Mobile renderer layout overflow and navigation dedup for 390px viewport
- 43 security review findings addressed for WebUI server mode
- SHA256 checksum verification added to install script

### Security
- WebUI server mode includes Bearer token authentication
- `rehypeSanitize` added to markdown rendering pipeline
- Archive ID validation hardened against path traversal

## [1.5.3] - 2026-02-22

### Added
- Deep linking from Token Stats view to detailed session conversation
- Brushing UI refinement with single-select brushing and translucent pixel view

### Changed
- Comprehensive type safety improvements with proper type guards for `ClaudeMessage` union type
- Extracted `toolIconUtils.ts` and refactored `toolSummaries.ts` for reduced complexity
- Memoized tool frequency calculations to prevent unnecessary re-renders

### Fixed
- React "Rule of Hooks" violation in `App.tsx`
- Production build failures caused by missing Aptabase environment variables
- Infinite loading when switching sessions from Board view via optimistic store updates

## [1.5.2] - 2026-02-21

### Added

- Update Notes in Modal: Auto-update modal now shows release name and release notes from updater metadata.
- One-click Issue Report from Update Failure: Failure state now opens the feedback modal with updater diagnostics prefilled for faster bug reporting.

### Changed

- Updater Stage UX: Download, install, and restart stages are separated and reflected in UI states for clearer progress feedback.

### Fixed

- Updater Error Mapping: Distinguishes install-stage and restart-stage failures to avoid misleading `Download failed` messages after successful payload download.
- Release Workflow Auth: Split GitHub token usage between main repository and tap repository access in updater release workflow.

## [1.0.0-beta.4] - 2025-12-21

### Added

- Global Aggregated Dashboard: View aggregated statistics across all projects in a single dashboard
- Accurate Session Time Calculation: Session duration now calculated precisely from message timestamps
- Accurate Pricing Information: Token usage cost calculation with accurate pricing model
- Linux Build Support: Added comprehensive Linux build support with cross-platform automation
- Unit Tests: Added Vitest unit tests for tauri.conf.json validation and importability
- Update Check Caching: Added update check result caching utility and force update check feature

### Changed

- Default Language: Changed default language from Korean to English for better international accessibility
- Search Performance: Optimized search performance for large JSONL files with improved indexing
- JSONL Loading Optimization: Analyzed and optimized batch size for better loading performance
- Build System: Enhanced build system with multi-package-manager support

### Fixed

- Complete i18n Coverage: Removed all hardcoded Korean text that was ignoring language settings
- Auto Language Detection: App automatically detects and displays in user's system language on first launch
- Security Patches: Applied critical security patches and code quality improvements

## [1.0.0-beta.3] - 2025-07-03

### Added
- Multi-language support: 5 languages (Korean, English, Japanese, Simplified/Traditional Chinese)
- Feedback system: Category-based feedback submission with GitHub integration
- Language selection menu: Real-time language switching in settings

### Changed
- File reading performance improvements with file size estimation
- Library consolidation: Unified syntax highlighting library
- README simplified: 46% reduction focused on core features

## [1.0.0-beta.2] - 2025-07-02

### Added
- Analytics Dashboard: Usage patterns, token usage, activity heatmap
- Auto-update system: Priority-based update notifications
- Thinking content display: Formatted Claude thinking process

### Changed
- Pagination: Fast initial loading with 100-message batches
- HeadlessUI replaced with Radix UI
- Lucide React icon library adopted

## [1.0.0-beta.1] - 2025-06-30

### Added
- Project/session browser: Hierarchical tree structure for Claude Code conversations
- Full-text search across all conversation history
- Syntax highlighting for all programming languages
- Token usage statistics: Per-project, per-session analysis and visualization
- Dark mode support: Dark, light, and system mode
- Virtual scrolling for large message lists
- Image rendering support
- Diff viewer for file changes
