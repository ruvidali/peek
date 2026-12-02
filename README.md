# peek

peek is one binary for Google Sheets. You browse and edit sheets in its terminal UI. Agents read them through its MCP server, which never returns contact columns.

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
| `r` | Reload the workbook |
| `?` | Show the keys |
| `q` | Quit |

To try the TUI without a key, run `cargo run --features demo -- open demo`. It opens an in-memory workbook and never touches your registry. Builds without `--features demo` leave the demo out.

## Use with an agent

`peek mcp` gives agents five read-only tools over stdio: `list_spreadsheets`, `list_tabs`, `get_headers`, `read_columns`, and `count`. Agents see only the spreadsheets you register. peek blocks the columns that hold contact data, so an agent cannot read them, filter on them, or group by them.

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

   The client starts `peek mcp` itself. peek reads the registry on every tool call, so a running server picks up `sheet add`, `sheet block`, and `sheet unblock` without a restart. If the key is missing or unreadable, `peek mcp` still starts, and every tool call returns the setup step to run. Some clients show only "failed to start" for a server that exits.
