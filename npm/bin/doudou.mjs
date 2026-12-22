#!/usr/bin/env node

import { spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

import { cachedBinaryPath, ensureBinary, resolvePlatformSpec } from "../lib/binary.mjs";
import { recordManagedSkill, runUninstall, runUpdate } from "../lib/managed.mjs";
import {
  firstCommand,
  parseLauncherOptions,
  resolveDoudouHome,
  resolveSkillDirectory,
} from "../lib/options.mjs";
import { ensureSkill } from "../lib/skill-installer.mjs";

const packageRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..", "..");
const packageVersion = JSON.parse(
  fs.readFileSync(path.join(packageRoot, "package.json"), "utf8"),
).version;

function emitError(code, message, details = undefined) {
  const record = { event: "error", code, message };
  if (details) record.details = details;
  process.stderr.write(`${JSON.stringify(record)}\n`);
}

async function main() {
  let options;
  try {
    options = parseLauncherOptions(process.argv.slice(2));
  } catch (error) {
    emitError("LAUNCHER_ARGUMENT_INVALID", error.message);
    return 2;
  }

  const target = resolveSkillDirectory({ explicit: options.skillDirectory });
  const doudouHome = resolveDoudouHome({ explicit: options.homeDirectory });
  const command = firstCommand(options.forwarded);
  const commandArgs = [];
  let missingPathOption = null;
  for (let i = 0; i < options.forwarded.length; i += 1) {
    const arg = options.forwarded[i];
    if (arg === "--") {
      commandArgs.push(...options.forwarded.slice(i));
      break;
    }
    if (arg === "--home" || arg === "--data-root") {
      const next = options.forwarded[i + 1];
      if (!next || next.startsWith("-")) {
        missingPathOption = arg;
        continue;
      }
      i += 1;
      continue;
    }
    if (arg === "--chrome-flags") {
      if (i + 1 >= options.forwarded.length) {
        missingPathOption = arg;
        continue;
      }
      i += 1;
      continue;
    }
    if (arg === "--home=" || arg === "--data-root=") {
      missingPathOption = arg.slice(0, -1);
      continue;
    }
    if (
      (arg.startsWith("--home=") && arg.length > "--home=".length) ||
      (arg.startsWith("--data-root=") && arg.length > "--data-root=".length) ||
      arg.startsWith("--chrome-flags=")
    ) {
      continue;
    }
    commandArgs.push(arg);
  }

  if (commandArgs[0] === "uninstall") {
    const uninstallArgs = commandArgs.slice(1);
    if (missingPathOption) {
      emitError(
        "LAUNCHER_ARGUMENT_INVALID",
        `${missingPathOption} requires a directory path.`,
      );
      return 2;
    }
    if (uninstallArgs.includes("--help") || uninstallArgs.includes("-h")) {
      process.stdout.write(
        "Usage: doudou uninstall\n\nStop running Doudou brokers, remove managed Skill files and cached binaries, and uninstall @follenfang/doudou if installed globally.\n",
      );
      return 0;
    }
    if (uninstallArgs.length > 0) {
      emitError(
        "LAUNCHER_ARGUMENT_INVALID",
        `Unknown argument for uninstall: ${uninstallArgs[0]}. Supported usage: doudou uninstall [--help]`,
      );
      return 2;
    }
    try {
      let cachedBin;
      try {
        cachedBin = cachedBinaryPath(doudouHome, packageVersion, resolvePlatformSpec());
      } catch {
        cachedBin = undefined;
      }
      const result = runUninstall({ doudouHome, target, packageRoot, cachedBin });
      process.stdout.write(`${JSON.stringify(result)}\n`);
      return result.npm_uninstall_attempted && !result.npm_package_removed ? 1 : 0;
    } catch (error) {
      emitError(error.code || "DOUDOU_UNINSTALL_FAILED", error.message, error.details);
      return 1;
    }
  }

  if (commandArgs[0] === "update") {
    const updateArgs = commandArgs.slice(1);
    if (missingPathOption) {
      emitError(
        "LAUNCHER_ARGUMENT_INVALID",
        `${missingPathOption} requires a directory path.`,
      );
      return 2;
    }
    if (updateArgs.includes("--help") || updateArgs.includes("-h")) {
      process.stdout.write(
        "Usage: doudou update [--check]\n\nCheck for or install the latest @follenfang/doudou release.\n",
      );
      return 0;
    }
    const invalidFlag = updateArgs.find((arg) => arg !== "--check");
    if (invalidFlag) {
      emitError(
        "LAUNCHER_ARGUMENT_INVALID",
        `Unknown argument for update: ${invalidFlag}. Supported usage: doudou update [--check]`,
      );
      return 2;
    }
    try {
      const result = runUpdate({
        currentVersion: packageVersion,
        check: updateArgs.includes("--check"),
        packageRoot,
      });
      process.stdout.write(`${JSON.stringify(result)}\n`);
      return 0;
    } catch (error) {
      emitError("UPDATE_FAILED", error.message);
      return 1;
    }
  }

  if (
    commandArgs.length === 1 &&
    !missingPathOption &&
    new Set(["--version", "-version", "-V", "-v"]).has(commandArgs[0])
  ) {
    process.stdout.write(`doudou ${packageVersion}\n`);
    return 0;
  }

  // Ensure the managed Agent Skill is installed even on first-run `npx ... doctor`.
  // If Skill installation fails during `doctor` (e.g. read-only or unmanaged directory),
  // emit a structured warning to stderr and continue running diagnostics.
  try {
    await ensureSkill({ packageRoot, target });
    recordManagedSkill(target, doudouHome);
  } catch (error) {
    if (command === "doctor") {
      process.stderr.write(
        `${JSON.stringify({
          event: "warning",
          code: "SKILL_INSTALL_FAILED",
          message: error.message,
          details: { target },
        })}\n`,
      );
    } else {
      emitError("SKILL_INSTALL_FAILED", error.message, { target });
      return 1;
    }
  }

  let binary;
  try {
    binary = await ensureBinary({ version: packageVersion, doudouHome });
  } catch (error) {
    emitError(error.code || "BINARY_INSTALL_FAILED", error.message, error.details);
    return 1;
  }

  const run = spawnSync(binary.path, options.forwarded, {
    stdio: "inherit",
    windowsHide: false,
  });
  if (run.error) {
    emitError("BINARY_LAUNCH_FAILED", run.error.message, { binary: binary.path });
    return 1;
  }
  return run.status ?? 1;
}

process.exitCode = await main();
