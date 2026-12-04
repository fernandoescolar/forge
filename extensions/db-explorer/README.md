# Database Explorer

Browse and edit SQL Server, PostgreSQL, MySQL, MariaDB, SQLite, MongoDB and Redis databases from Forge's **Databases** panel.

- **Connections**: add one with **+**. Passwords and connection strings are kept in the system keychain. MongoDB takes connection strings, and Redis takes URLs or Sentinel. *Add Connection from appsettings…* reads them from .NET projects.
- **Browse and edit**: databases, schemas, tables and views as a tree. Rows open a page at a time, with sorting and a *WHERE* filter. Cells can be edited in tables with a primary key, and all changes are saved in one transaction.
- **Queries**: SQL tabs with completion of tables, columns and keywords. Each result opens in its own tab, and queries can be cancelled. A history keeps the last 200 queries, and results export to CSV or JSON.
- **Diagrams**: the entity-relationship diagram of a schema or database, which can be saved as SVG.
- **MongoDB and Redis**: collections and documents with filters, sorting and editing. Redis keys of every type, found with `SCAN`, plus a console.
- **Agents**: agents can list connections, read a schema and run queries. Anything that isn't a read asks you first.

It brings its own native program, `forge-sql`, built for macOS, Linux and Windows. Settings (page size, row limit, confirmations) are in *Settings › Database Explorer*. The full guide is in [Forge's user guide](https://github.com/fernandoescolar/forge/blob/main/docs/GUIDE.md#database-explorer).
