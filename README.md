# peek

peek is one binary for Google Sheets. Agents read sheets through its MCP server, which never returns contact columns.

## Use with an agent

`peek mcp` gives agents five read-only tools over stdio: `list_spreadsheets`, `list_tabs`, `get_headers`, `read_columns`, and `count`. Agents see only the spreadsheets you register. peek blocks the columns that hold contact data, so an agent cannot read them, filter on them, or group by them.

1. Set up the service account once. `peek auth guide` prints the Google Cloud steps, and `peek auth import <downloaded-key.json> --remove-source` installs the key.

2. Share the spreadsheet with the service account's email, which `peek auth status` prints. Then register the spreadsheet:

   ```sh
   peek sheet add https://docs.google.com/spreadsheets/d/<id>/edit --alias accounts
   ```

   `sheet add` lists the columns it blocks for agents. peek blocks a column when its header names contact data, such as Email, Phone, Address, or Postcode. It also blocks a column when any of its first 200 filled cells is an email address.

3. Block a column that the rules miss, or open one that they block by mistake:

   ```sh
   peek sheet block accounts "Customer Name"
   peek sheet unblock accounts "Contact Status"
   ```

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
