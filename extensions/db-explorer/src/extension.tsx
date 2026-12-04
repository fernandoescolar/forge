// Database Explorer: browse SQL Server, PostgreSQL, MySQL/MariaDB and SQLite databases,
// open tables and views, edit their rows and run your own queries; MongoDB's collections,
// finding, aggregating and editing their documents; and Redis's keys (of every type, with
// TTLs) and a console. Agents can use the SQL connections too (agentTools.ts).
//
// The databases are reached through `forge-sql` (sidecar/), a program shipped with the
// extension in bin/<platform>/ and started with `forge.process.sidecar`.
import { forge } from '@forge-ide/api';
import type { ExtensionContext } from '@forge-ide/api';
import { sql } from './client';
import { Explorer } from './explorer';
import * as store from './store';
import { openConnectionForm, openEfConnections, openQuery } from './tabs';
import * as history from './history';
import { registerAgentTools } from './agentTools';

export async function activate(ctx: ExtensionContext) {
  await store.init(ctx);
  history.init(ctx);
  store.onNeedPassword((id) => openConnectionForm(id, 'Type the password to connect (it is not saved).'));

  // Agents can see the connections and their schema, and run queries the user approves.
  ctx.subscriptions.push(...registerAgentTools());
  ctx.subscriptions.push(
    forge.panels.register({ id: 'db-explorer', title: 'Databases', icon: 'database_zap', layout: 'fill', render: () => <Explorer /> }),
    forge.commands.register('db-explorer.addConnection', 'Add Connection', () => openConnectionForm(null)),
    forge.commands.register('db-explorer.addFromAppSettings', 'Add Connection from appsettings…', () => openEfConnections()),
    forge.commands.register('db-explorer.newQuery', 'New Query', () => {
      const target = store.currentTarget();
      if (!target) return forge.window.showMessage('Add a connection first.', 'warning');
      openQuery(target.connectionId, target.database);
    }),
    forge.commands.register('db-explorer.runFile', 'Open the Active File (or Selection) in a Query', async () => {
      const editor = await forge.editor.active();
      if (!editor) return forge.window.showMessage('Open a .sql file first.', 'warning');
      const text = editor.selectedText || (await forge.editor.getText()) || '';
      const target = store.currentTarget();
      if (!target) return forge.window.showMessage('Add a connection first.', 'warning');
      openQuery(target.connectionId, target.database, text);
    }),
  );
}

export function deactivate() {
  sql.stop();
}
