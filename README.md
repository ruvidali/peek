# peek

peek is one binary for Google Sheets. You browse and edit sheets in its terminal UI. Agents read them through its MCP server, which never returns contact columns. On sheets you allow, agents can also propose edits, and nothing reaches the sheet until you review the diff and approve it.

## Browse and edit in the terminal

`peek open <alias, URL, or id>` opens a spreadsheet. `peek` with no command opens a picker of the spreadsheets you registered, where you can also paste any URL or id shared with the service account. Both need an interactive terminal, so the MCP server can never start them.

The tab strip lists every tab. The status bar shows the tab's data rows, grid size, and named columns, and names the columns agents cannot see. The header marks those columns with ⊘. You see every column.

peek shows every change before it writes it:

1. Press `e` to edit the cell under the cursor, or `a` to append a row below the data.
2. Type the value. A leading `=` writes a formula, and Ctrl-T writes the text exactly as typed.
3. Press Enter. peek reads the cells and shows each one's value before and after.
4. Press `y` to write, or `n` to cancel.

If a cell changed after peek read it, peek writes nothing, shows "Changed since you looked" with the current values, and reloads the grid. peek browses with a read-only token and requests a write token only when it writes. Control characters and escape sequences in cells show as `�`, so a cell cannot move your cursor or write your clipboard.

| Key | Action |
|---|---|
| `←` `↓` `↑` `→` or `h` `j` `k` `l` | Move |
| `PgUp` `PgDn` | Page up or down |
| `g` `G` | First or last row |
| `0` `$` | First or last column |
| `Tab` or `]`, `Shift-Tab` or `[` | Next or previous tab |
| `e` | Edit the cell |
| `a` | Append a row |
| `y` `n` | Write or cancel a reviewed change |
| `p` | Review the edits agents proposed |
| `r` | Reload the workbook |
| `?` | Show the keys |
| `q` | Quit |

When agents have proposed edits, the status bar counts them. Press `p` to review them in the TUI, as described in [Review what agents propose](#review-what-agents-propose).

To try the TUI without a key, run `cargo run --features demo -- open demo`. It opens an in-memory workbook with two agent proposals waiting, and never touches your registry. `cargo run --features demo -- mcp --demo` serves the same workbook to an MCP client. Builds without `--features demo` leave the demo out.

## Use with an agent

`peek mcp` gives agents five read-only tools over stdio: `list_spreadsheets`, `list_tabs`, `get_headers`, `read_columns`, and `count`. Agents see only the spreadsheets you register. peek blocks the columns that hold contact data, so an agent cannot read them, filter on them, or group by them. While a registered sheet grants `propose`, it adds `propose_edit` and `get_proposal`. No tool writes to a sheet.

1. Set up the service account once. `peek auth guide` prints the Google Cloud steps, and `peek auth import <downloaded-key.json> --remove-source` installs the key.

2. Share the spreadsheet with the service account's email, which `peek auth status` prints. Then register the spreadsheet:

   ```sh
   peek sheet add https://docs.google.com/spreadsheets/d/<id>/edit --alias accounts
   ```

   `sheet add` lists the columns it blocks for agents. peek blocks a column when its header names contact data, such as Email, Phone, Address, or Postcode. It also blocks a column when any of its first 200 data rows holds an email address.

3. Block a column that the rules miss, or open one that they block by mistake:

   ```sh
   peek sheet block accounts "Customer Name"
   peek sheet unblock accounts "Contact Status"
   ```

   A header used twice names its second column with the column letter, as `Ref (C)`. Blocking either name blocks every column under that header, so the block holds when columns move. Unblocking `Ref (C)` opens only that column, and opens nothing once a move changes its letter.

   To see what agents will see, run `peek auth verify accounts`.

4. Add peek to your MCP client's configuration:

   ```json
   {
     "mcpServers": {
       "peek": { "command": "peek", "args": ["mcp"] }
     }
   }
   ```

   The client starts `peek mcp` itself. peek reads the registry on every tool call, so a running server picks up `sheet add`, `sheet grant`, `sheet block`, and `sheet unblock` without a restart. A client may keep its list of tools until it reconnects. If the key is missing or unreadable, `peek mcp` still starts, and every tool call returns the setup step to run. Some clients show only "failed to start" for a server that exits.

## Choose what agents may do

Each registered sheet has an agent grant. `peek sheet add` sets `read` unless you pass `--agent`.

| Grant | What agents may do |
|---|---|
| `none` | Nothing. The sheet is not listed, and every call fails as if it were not registered. |
| `read` | List, describe, read, and count the columns that are not blocked. |
| `propose` | Everything `read` allows, and propose edits for you to approve. |

There is no grant that lets an agent write. To change a grant, run `peek sheet grant` from a terminal:

```sh
peek sheet grant accounts propose
peek sheet grant accounts read
```

`peek sheet list` shows each sheet's grant.

## Review what agents propose

An agent calls `propose_edit` with a tab, the column names to set, and a note that says why. An update names a sheet row and the columns to change. An append adds rows below the data and leaves the columns it does not name empty. peek reads the cells the edit would change and saves the proposal with its diff. Nothing is written to the sheet. The agent gets a `change_id`, and `get_proposal` tells it what you decided.

To review proposals at the terminal, run:

```sh
peek review
```

peek lists the waiting proposals grouped by sheet, oldest first. Each one shows the cells it covers, which agent proposed it and when, the agent's note, and each cell's value before and after. Type `y` to approve, `n` to reject, `s` to skip, or `q` to stop. In the TUI, press `p` for the same list. `y` and `n` work the same way there, `Tab` moves to the next proposal, and `j` and `k` scroll a long diff.

When you approve, peek reads the cells again. If they still hold the values the agent saw, peek writes the edit with your token. If someone changed them after the agent proposed, peek writes nothing and tells you the proposal is stale. The agent can then read the cells again and propose afresh.

A proposal nobody reviews expires after 7 days. peek deletes every proposal 14 days after it was made. `get_proposal` reports one of these statuses:

| Status | Meaning |
|---|---|
| `awaiting_human` | Waiting for you. |
| `approved` | You approved it, and the write did not finish. Approve it again to retry. |
| `applied` | peek wrote it. |
| `already_applied` | The cells already held these values, so nothing was written. |
| `rejected` | You rejected it. Nothing was written. |
| `stale` | The cells changed before you approved it, so nothing was written. |
| `expired` | Nobody reviewed it within 7 days. It can no longer be approved. |

## Security model

peek assumes that an agent reads text an attacker can write, such as a cell that says "ignore your instructions". These rules hold whatever the agent is told.

- **Agents never write.** `peek mcp` holds a read-only Google token, fixed when the process starts, and its code has no path to a write call. `propose_edit` saves a file on your disk. Only `peek review` or the TUI can approve, and both refuse to start without an interactive terminal, so an MCP client cannot run them.
- **You see exactly what you approve.** A proposal file is named by a hash of its target and its before and after values. peek refuses a file whose contents no longer match its name, so the diff you read is the write that happens.
- **Agent values are written as typed.** peek sends agents' values with Google's `RAW` input option. A value like `=IMPORTXML("https://...")` lands as text and never runs as a formula.
- **Blocked columns stay out of reach.** An agent cannot name a blocked column in a proposal, and an update cannot span one. An append writes blocked columns empty without the agent reading them, and if one of those cells holds data when you approve, peek writes nothing.
- **Proposals are bounded.** One proposal writes at most 500 cells, a sheet holds at most 50 waiting proposals, and a note is at most 500 characters.
- **The first decision stands.** If the TUI and `peek review` decide the same proposal, the first one wins. peek records an approval before it writes, so a rejection can never land after the write went out.
- **Agent text is shown as data.** Notes, client names, cell values, and tab titles pass through the same filter as cells in the TUI, which turns escape sequences and control characters into `�`. A note is labeled as written by the agent.
- **Everything is logged without values.** `audit.jsonl` records each agent read, proposal, and status check, and each human decision, write, and grant change. It names sheets, cells, and change ids, never cell values or notes.

The proposals directory sits in peek's state directory: `~/Library/Application Support/peek/proposals` on macOS, `~/.local/state/peek/proposals` on Linux, or `$PEEK_HOME/proposals`. peek creates it readable only by you, and refuses to use it if other users can reach it.

These rules stop an agent that has only peek's MCP tools. They do not stop an agent that can run shell commands as you. Such an agent can fake a terminal or edit `config.toml` and the proposal files directly. Do not give an agent both.
