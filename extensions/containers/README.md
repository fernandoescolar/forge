# Containers

Docker containers and images in Forge's **Containers** panel, grouped by Compose project. It runs the `docker` CLI, so it works with Docker Desktop, OrbStack, Colima, or Podman (set *Docker command* to `podman`), and follows Docker's events as they happen.

- **Containers**: each Compose project shows its services with their status, health and published ports. You can start, stop, restart, pause and remove them, and inspect any of them in a tab.
- **Logs and shells**: open in Forge terminals. *Follow Logs* shows the last lines and then the new ones as they arrive, and *Open Shell* runs a shell inside the container.
- **Compose**: *Up*, *Start*, *Stop*, *Restart* and *Down* for a project. *Containers: Compose Up* works on the active compose file.
- **Images**: their size and age, which ones are in use, and inspect or remove.
- **Agents**: agents can list containers and read their logs. Starting, stopping, restarting or bringing a project up asks you first.

Settings (the Docker command, the shell, log lines, confirmations) are in *Settings › Containers*. The full guide is in [Forge's user guide](https://github.com/fernandoescolar/forge/blob/main/docs/GUIDE.md#containers).
