# Alewo-Hub Roadmap

## Under consideration

- Start the gateway and public access automatically after a reboot
- A fixed public address that stays the same when the tunnel restarts

## Non-goals

- **Faster conventional servers.** The gateway saves tokens and round trips. It cannot speed up a plugin itself. Use an Alewo Native plugin for that.
- **Telemetry.** Alewo-Hub sends no usage data. Plugins and the chosen tunnel make their own connections.
- **Access to files or the network from scripts.** Scripts reach the outside only through plugins.
- **Utility libraries in the sandbox.** Plain JavaScript is enough, and a small sandbox is easier to review.
