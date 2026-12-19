# Upgrading Alewo-Hub

## v1.1.0

Run the installer and choose **Reinstall/Repair**, then `./scripts/alewo-hub client-skill claude codex` to replace the older command. Installed plugins and sign-ins are kept.

If `alewo.toml` or a manifest refers to an environment variable as `${NAME}`, the gateway still receives it. Other shell variables are no longer passed on.

## v1.0.0

Rename the configuration file in the installation directory to `alewo.toml`, replace the API object in saved scripts with `alewo`, and change environment variable prefixes to `ALEWO_`. Plugins, credentials and client tokens keep their format.
