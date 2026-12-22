import { spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";

import { resolvePlatformSpec } from "./binary.mjs";
import { INSTALL_STAMP, INSTALL_STAMP_SCHEMA } from "./skill-installer.mjs";

const PACKAGE_NAME = "@follenfang/doudou";
const MANAGED_INSTALL_SCHEMA = "doudou.npm-managed-install.v1";
const MANAGED_INSTALL_FILE = "managed-install.json";

function atomicWriteJson(filename, value) {
  fs.mkdirSync(path.dirname(filename), { recursive: true });
  const temp = `${filename}.${process.pid}.${Date.now()}.tmp`;
  fs.writeFileSync(temp, `${JSON.stringify(value, null, 2)}\n`, { encoding: "utf8", mode: 0o600 });
  fs.renameSync(temp, filename);
}

export function readManagedInstall(doudouHome) {
  const filename = path.join(doudouHome, MANAGED_INSTALL_FILE);
  try {
    const value = JSON.parse(fs.readFileSync(filename, "utf8"));
    if (value?.schema === MANAGED_INSTALL_SCHEMA && Array.isArray(value.targets)) {
      return value;
    }
  } catch {
    // Missing or unreadable registry falls back to empty.
  }
  return { schema: MANAGED_INSTALL_SCHEMA, package_name: PACKAGE_NAME, targets: [] };
}

export function recordManagedSkill(target, doudouHome) {
  const resolved = path.resolve(target);
  if (resolved === path.parse(resolved).root) return;
  const state = readManagedInstall(doudouHome);
  const targets = state.targets
    .filter((entry) => typeof entry?.path === "string" && path.resolve(entry.path) !== resolved)
    .map((entry) => ({ path: path.resolve(entry.path), registered_at: entry.registered_at }));
  targets.push({ path: resolved, registered_at: new Date().toISOString() });
  targets.sort((a, b) => a.path.localeCompare(b.path));
  atomicWriteJson(path.join(doudouHome, MANAGED_INSTALL_FILE), {
    schema: MANAGED_INSTALL_SCHEMA,
    package_name: PACKAGE_NAME,
    targets,
  });
}

const SAFE_NPM_ARG_RE = /^[A-Za-z0-9@._/-]+$/;
const STRICT_SEMVER_RE = /^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$/;

export function isValidSemver(value) {
  return typeof value === "string" && STRICT_SEMVER_RE.test(value.trim());
}

export function runNpmSync(args, platform = process.platform) {
  if (!Array.isArray(args) || args.length === 0 || !args.every((arg) => typeof arg === "string" && SAFE_NPM_ARG_RE.test(arg))) {
    throw new Error("Refusing to invoke npm with unsafe arguments.");
  }
  if (platform === "win32") {
    const candidates = [
      process.env.npm_execpath,
      path.join(path.dirname(process.execPath), "node_modules", "npm", "bin", "npm-cli.js"),
    ].filter((item) => typeof item === "string" && item.endsWith(".js") && fs.existsSync(item));
    if (candidates.length > 0) {
      return spawnSync(process.execPath, [candidates[0], ...args], {
        encoding: "utf8",
        windowsHide: true,
        shell: false,
      });
    }
    return spawnSync(process.env.ComSpec || "cmd.exe", ["/d", "/s", "/c", "npm.cmd", ...args], {
      encoding: "utf8",
      windowsHide: true,
      shell: false,
    });
  }
  return spawnSync("npm", args, {
    encoding: "utf8",
    windowsHide: true,
    shell: false,
  });
}

function isNpxInstall(packageRoot) {
  return path.resolve(packageRoot).split(path.sep).includes("_npx");
}

function normalizePathForCompare(dir, platform = process.platform) {
  let resolved;
  try {
    resolved = fs.realpathSync(dir);
  } catch {
    resolved = path.resolve(dir);
  }
  return platform === "win32" ? resolved.toLowerCase() : resolved;
}

function isGlobalNpmInstall(packageRoot, platform = process.platform) {
  if (isNpxInstall(packageRoot)) return false;
  const probe = runNpmSync(["root", "-g"], platform);
  if (probe.status !== 0) return false;
  const globalRoot = (probe.stdout || "").trim();
  if (!globalRoot) return false;
  const normPkg = normalizePathForCompare(packageRoot, platform);
  const normGlobal = normalizePathForCompare(globalRoot, platform);
  return normPkg === normGlobal || normPkg.startsWith(`${normGlobal}${path.sep}`);
}

export function compareSemver(a, b) {
  const split = (raw) => {
    const withoutBuild = String(raw || "").trim().replace(/^v/, "").split("+")[0];
    const dash = withoutBuild.indexOf("-");
    const coreStr = dash === -1 ? withoutBuild : withoutBuild.slice(0, dash);
    const preStr = dash === -1 ? "" : withoutBuild.slice(dash + 1);
    const core = coreStr.split(".").map((part) => Number(part) || 0);
    const pre = preStr ? preStr.split(".") : [];
    return { core, pre };
  };
  const va = split(a);
  const vb = split(b);
  for (let i = 0; i < 3; i += 1) {
    if ((va.core[i] || 0) !== (vb.core[i] || 0)) {
      return (va.core[i] || 0) - (vb.core[i] || 0);
    }
  }
  if (va.pre.length === 0 && vb.pre.length === 0) return 0;
  if (va.pre.length === 0) return 1;
  if (vb.pre.length === 0) return -1;
  const maxLen = Math.max(va.pre.length, vb.pre.length);
  for (let i = 0; i < maxLen; i += 1) {
    if (i >= va.pre.length) return -1;
    if (i >= vb.pre.length) return 1;
    const ia = va.pre[i];
    const ib = vb.pre[i];
    if (ia === ib) continue;
    const na = /^\d+$/.test(ia);
    const nb = /^\d+$/.test(ib);
    if (na && nb) return Number(ia) - Number(ib);
    if (na) return -1;
    if (nb) return 1;
    return ia < ib ? -1 : 1;
  }
  return 0;
}

export function runUpdate({ currentVersion, check, packageRoot, platform = process.platform }) {
  const view = runNpmSync(["view", PACKAGE_NAME, "version"], platform);
  if (view.status !== 0) {
    throw new Error(`Failed querying npm registry: ${view.stderr || view.stdout || "npm view failed"}`);
  }
  const latest = (view.stdout || "").trim();
  if (!isValidSemver(latest)) {
    throw new Error(`Invalid version returned by npm registry: ${JSON.stringify(latest)}`);
  }
  const updateAvailable = compareSemver(latest, currentVersion) > 0;
  const npxMode = isNpxInstall(packageRoot);
  const globalMode = !npxMode && isGlobalNpmInstall(packageRoot, platform);

  if (check || !updateAvailable || !globalMode) {
    return {
      schema: "doudou.npm-update-result.v1",
      current_version: currentVersion,
      latest_version: latest,
      update_available: updateAvailable,
      mode: npxMode ? "npx" : !globalMode ? "local" : check ? "check" : "current",
      updated: false,
    };
  }

  const install = runNpmSync(["install", "-g", `${PACKAGE_NAME}@${latest}`], platform);
  if (install.status !== 0) {
    throw new Error(`Global update failed: ${install.stderr || install.stdout}`);
  }
  return {
    schema: "doudou.npm-update-result.v1",
    current_version: currentVersion,
    latest_version: latest,
    update_available: true,
    mode: "global",
    updated: true,
  };
}

function inspectManagedSkill(target) {
  const resolved = path.resolve(target);
  if (resolved === path.parse(resolved).root) {
    return { target: resolved, status: "preserved_unmanaged" };
  }
  if (!fs.existsSync(resolved)) {
    return { target: resolved, status: "missing" };
  }
  try {
    const stamp = JSON.parse(fs.readFileSync(path.join(resolved, INSTALL_STAMP), "utf8"));
    if (stamp?.schema === INSTALL_STAMP_SCHEMA && stamp?.package_name === PACKAGE_NAME) {
      return { target: resolved, status: "managed", stamp };
    }
  } catch {
    // Not a managed directory.
  }
  return { target: resolved, status: "preserved_unmanaged" };
}

function removeManagedSkillFiles(targetDir, stamp) {
  const managedFiles = Array.isArray(stamp?.managed_files)
    ? stamp.managed_files
    : stamp?.file_stats && typeof stamp.file_stats === "object"
      ? Object.keys(stamp.file_stats)
      : ["SKILL.md", "agents/openai.yaml"];
  const resolvedRoot = path.resolve(targetDir);
  for (const rel of managedFiles) {
    const abs = path.resolve(resolvedRoot, ...rel.split("/"));
    if (!abs.startsWith(`${resolvedRoot}${path.sep}`)) continue;
    fs.rmSync(abs, { force: true });
    let parent = path.dirname(abs);
    while (parent !== resolvedRoot && parent.startsWith(`${resolvedRoot}${path.sep}`)) {
      try {
        if (fs.readdirSync(parent).length === 0) {
          fs.rmdirSync(parent);
        } else {
          break;
        }
      } catch {
        break;
      }
      parent = path.dirname(parent);
    }
  }
  fs.rmSync(path.join(resolvedRoot, INSTALL_STAMP), { force: true });
  try {
    if (fs.readdirSync(resolvedRoot).length === 0) {
      fs.rmdirSync(resolvedRoot);
      return "removed";
    }
  } catch {
    return "removed";
  }
  // Preserve a minimal marker so reinstalling into this directory recognizes it as previously
  // managed by Doudou while keeping user-added files intact.
  atomicWriteJson(path.join(resolvedRoot, INSTALL_STAMP), {
    schema: INSTALL_STAMP_SCHEMA,
    package_name: PACKAGE_NAME,
    target: resolvedRoot,
    managed_files: [],
    uninstalled: true,
    uninstalled_at: new Date().toISOString(),
  });
  return "removed_managed_files_only";
}

function parseSemverTuple(dirName) {
  const match = /^v(\d+)\.(\d+)\.(\d+)/.exec(dirName);
  if (!match) return [0, 0, 0];
  return [Number(match[1]), Number(match[2]), Number(match[3])];
}

function compareSemverDesc(a, b) {
  const va = parseSemverTuple(a);
  const vb = parseSemverTuple(b);
  for (let i = 0; i < 3; i += 1) {
    if (va[i] !== vb[i]) return vb[i] - va[i];
  }
  return b.localeCompare(a);
}

function isPidAlive(pid) {
  if (!Number.isInteger(pid) || pid <= 0) return false;
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return error?.code === "EPERM";
  }
}

function inspectRegisteredBrokers(doudouHome) {
  const brokersDir = path.join(doudouHome, "brokers");
  if (!fs.existsSync(brokersDir)) return { live: [], unreadable: [] };
  const live = [];
  const unreadable = [];
  let entries;
  try {
    entries = fs.readdirSync(brokersDir, { withFileTypes: true });
  } catch (error) {
    unreadable.push({ file: brokersDir, message: error.message });
    return { live, unreadable };
  }
  for (const entry of entries) {
    if (!entry.isFile() || !entry.name.endsWith(".json")) continue;
    const filePath = path.join(brokersDir, entry.name);
    let raw;
    try {
      raw = JSON.parse(fs.readFileSync(filePath, "utf8"));
    } catch (error) {
      unreadable.push({ file: filePath, message: error.message });
      continue;
    }
    if (!raw || typeof raw !== "object") {
      unreadable.push({ file: filePath, message: "Broker registration JSON is not an object." });
      continue;
    }
    const pid = Number(raw.pid);
    if (!Number.isInteger(pid) || pid <= 0) {
      unreadable.push({ file: filePath, message: "Broker registration JSON has an invalid pid." });
      continue;
    }
    if (isPidAlive(pid)) {
      live.push({
        pid,
        profile_id: raw.profile_id ?? null,
        executable: typeof raw.executable === "string" ? raw.executable : null,
      });
    }
  }
  return { live, unreadable };
}

function collectStopCandidateBinaries(doudouHome, cachedBin, liveBrokers) {
  const seen = new Set();
  const candidates = [];
  const push = (candidate) => {
    if (!candidate || typeof candidate !== "string") return;
    const resolved = path.resolve(candidate);
    if (seen.has(resolved)) return;
    if (fs.existsSync(resolved)) {
      seen.add(resolved);
      candidates.push(resolved);
    }
  };

  push(cachedBin);
  for (const broker of liveBrokers) {
    push(broker.executable);
  }
  const binDir = path.join(doudouHome, "bin");
  if (fs.existsSync(binDir)) {
    let currentTarget = null;
    try {
      currentTarget = resolvePlatformSpec().target;
    } catch {
      currentTarget = null;
    }
    const versionDirPattern = /^v\d+\.\d+\.\d+/;
    const versionDirs = fs
      .readdirSync(binDir, { withFileTypes: true })
      .filter((entry) => entry.isDirectory() && versionDirPattern.test(entry.name))
      .map((entry) => entry.name)
      .sort(compareSemverDesc);
    for (const dirName of versionDirs) {
      if (currentTarget) {
        for (const binName of ["doudou.exe", "doudou"]) {
          push(path.join(binDir, dirName, currentTarget, binName));
        }
      }
      for (const binName of ["doudou.exe", "doudou"]) {
        push(path.join(binDir, dirName, binName));
      }
    }
  }
  return candidates;
}

function parseStopAllReportedStopped(stdout) {
  const lines = String(stdout || "")
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter(Boolean);
  let sawResult = false;
  for (const line of lines) {
    let parsed;
    try {
      parsed = JSON.parse(line);
    } catch {
      continue;
    }
    const payload = parsed?.event === "result" && parsed?.result ? parsed.result : parsed;
    if (Array.isArray(payload?.results)) {
      sawResult = true;
      if (!payload.results.every((item) => item?.stopped !== false)) {
        return false;
      }
    }
  }
  return sawResult;
}

export function runUninstall({
  doudouHome,
  target,
  packageRoot,
  cachedBin,
  platform = process.platform,
}) {
  let brokersStopped = false;
  const initialBrokers = inspectRegisteredBrokers(doudouHome);
  const stopCandidates = collectStopCandidateBinaries(
    doudouHome,
    cachedBin,
    initialBrokers.live,
  );
  for (const candidateBin of stopCandidates) {
    const stop = spawnSync(candidateBin, ["--home", doudouHome, "broker", "stop-all"], {
      encoding: "utf8",
      windowsHide: true,
    });
    const reportedStopped = parseStopAllReportedStopped(stop.stdout);
    const afterStop = inspectRegisteredBrokers(doudouHome);
    if (
      stop.status === 0 &&
      afterStop.live.length === 0 &&
      afterStop.unreadable.length === 0 &&
      (reportedStopped || initialBrokers.live.length === 0)
    ) {
      brokersStopped = true;
      break;
    }
  }
  const remainingBrokers = inspectRegisteredBrokers(doudouHome);
  if (remainingBrokers.live.length > 0 || remainingBrokers.unreadable.length > 0) {
    const err = new Error(
      remainingBrokers.live.length > 0
        ? `Failed to stop ${remainingBrokers.live.length} running Doudou broker(s) before uninstall; keeping installed binaries so you can stop them cleanly.`
        : `Found ${remainingBrokers.unreadable.length} unreadable or corrupt broker registration file(s); refusing to delete binaries until verified.`,
    );
    err.code = "BROKER_STOP_FAILED";
    err.details = {
      remaining_brokers: remainingBrokers.live.map(({ pid, profile_id }) => ({
        pid,
        profile_id,
      })),
      unreadable_registrations: remainingBrokers.unreadable,
    };
    throw err;
  }

  const state = readManagedInstall(doudouHome);
  const targets = [
    ...new Set([...state.targets.map((entry) => path.resolve(entry.path)), path.resolve(target)]),
  ];
  const skills = [];
  for (const item of targets) {
    const inspection = inspectManagedSkill(item);
    if (inspection.status === "managed") {
      const removalStatus = removeManagedSkillFiles(inspection.target, inspection.stamp);
      skills.push({ target: inspection.target, status: removalStatus });
    } else {
      skills.push(inspection);
    }
  }

  const binDir = path.join(doudouHome, "bin");
  let binariesRemoved = false;
  if (fs.existsSync(binDir)) {
    const versionDirPattern = /^v\d+\.\d+\.\d+/;
    const targetDirPattern = /^[a-z0-9_]+-[a-z0-9_]+-[a-z0-9_-]+$/;
    const binArtifacts = ["doudou", "doudou.exe", "doudou.sha256", "doudou.exe.sha256"];
    const removeManagedBinArtifacts = (dir) => {
      for (const binName of binArtifacts) {
        const binPath = path.join(dir, binName);
        if (fs.existsSync(binPath)) {
          fs.rmSync(binPath, { force: true });
          binariesRemoved = true;
        }
      }
    };
    for (const entry of fs.readdirSync(binDir, { withFileTypes: true })) {
      if (!entry.isDirectory() || !versionDirPattern.test(entry.name)) continue;
      const versionDir = path.join(binDir, entry.name);
      removeManagedBinArtifacts(versionDir);
      for (const child of fs.readdirSync(versionDir, { withFileTypes: true })) {
        if (!child.isDirectory() || !targetDirPattern.test(child.name)) continue;
        const targetDir = path.join(versionDir, child.name);
        removeManagedBinArtifacts(targetDir);
        try {
          if (fs.readdirSync(targetDir).length === 0) {
            fs.rmdirSync(targetDir);
          }
        } catch {
          // Ignore non-empty target dir.
        }
      }
      try {
        if (fs.readdirSync(versionDir).length === 0) {
          fs.rmdirSync(versionDir);
        }
      } catch {
        // Ignore if directory is non-empty or already gone.
      }
    }
    if (cachedBin) {
      const resolvedBinDir = path.resolve(binDir);
      const resolvedCached = path.resolve(cachedBin);
      if (resolvedCached.startsWith(`${resolvedBinDir}${path.sep}`)) {
        for (const candidate of [resolvedCached, `${resolvedCached}.sha256`]) {
          if (fs.existsSync(candidate)) {
            fs.rmSync(candidate, { force: true });
            binariesRemoved = true;
          }
        }
        let parent = path.dirname(resolvedCached);
        while (parent !== resolvedBinDir && parent.startsWith(`${resolvedBinDir}${path.sep}`)) {
          try {
            if (fs.readdirSync(parent).length === 0) {
              fs.rmdirSync(parent);
              parent = path.dirname(parent);
              continue;
            }
          } catch {
            // Ignore non-empty parent.
          }
          break;
        }
      }
    }
    try {
      if (fs.readdirSync(binDir).length === 0) {
        fs.rmdirSync(binDir);
      }
    } catch {
      // Preserve non-empty user bin directory.
    }
  }
  fs.rmSync(path.join(doudouHome, MANAGED_INSTALL_FILE), { force: true });

  let npmAttempted = false;
  let npmRemoved = false;
  let npmUninstallError;
  if (isGlobalNpmInstall(packageRoot, platform)) {
    npmAttempted = true;
    const uninstall = runNpmSync(["uninstall", "-g", PACKAGE_NAME], platform);
    npmRemoved = uninstall.status === 0;
    if (!npmRemoved) {
      npmUninstallError =
        (uninstall.stderr || uninstall.error?.message || "npm uninstall -g failed").trim() ||
        "npm uninstall -g failed";
    }
  }

  return {
    schema: "doudou.npm-uninstall-result.v1",
    brokers_stopped: brokersStopped,
    skills,
    binaries_removed: binariesRemoved,
    npm_uninstall_attempted: npmAttempted,
    npm_package_removed: npmRemoved,
    ...(npmUninstallError ? { npm_uninstall_error: npmUninstallError } : {}),
    profiles_and_messages: "preserved",
    doudou_home: doudouHome,
  };
}
