#!/usr/bin/env node
"use strict";

const path = require("path");
const { spawnSync } = require("child_process");

const executable = process.platform === "win32" ? "alewo-hub.exe" : "alewo-hub";
const result = spawnSync(path.join(__dirname, "native", executable), process.argv.slice(2), {
  stdio: "inherit",
});
if (result.error) {
  console.error(`Unable to start alewo-hub: ${result.error.message}`);
  console.error("Reinstall alewo-hub with npm lifecycle scripts enabled to download its binaries.");
  process.exitCode = 1;
} else if (result.signal) {
  process.kill(process.pid, result.signal);
} else {
  process.exitCode = result.status === null ? 1 : result.status;
}
