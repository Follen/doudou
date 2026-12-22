import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import {
  assetName,
  cachedBinaryPath,
  ensureBinary,
  parseChecksum,
  resolvePlatformSpec,
} from "../lib/binary.mjs";
import {
  firstCommand,
  parseLauncherOptions,
  resolveDoudouHome,
  resolveSkillDirectory,
} from "../lib/options.mjs";
import { compareSemver, isValidSemver, runNpmSync, runUninstall } from "../lib/managed.mjs";
import { ensureSkill, INSTALL_STAMP } from "../lib/skill-installer.mjs";

const packageRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..", "..");

function makeTempDir(prefix) {
  return fs.mkdtempSync(path.join(os.tmpdir(), prefix));
}

function createArchive(sourceDir, binName, archivePath, ext) {
  if (ext === "tar.gz") {
    const res = spawnSync("tar", ["-czf", archivePath, "-C", sourceDir, binName], {
      encoding: "utf8",
      windowsHide: true,
    });
    assert.equal(res.status, 0, res.stderr);
    return;
  }
  const tarRes = spawnSync("tar", ["-a", "-cf", archivePath, "-C", sourceDir, binName], {
    encoding: "utf8",
    windowsHide: true,
  });
  if (tarRes.status === 0) return;
  const psRes = spawnSync(
    "powershell",
    [
      "-NoProfile",
      "-NonInteractive",
      "-Command",
      `Compress-Archive -LiteralPath '${path.join(sourceDir, binName).replaceAll("'", "''")}' -DestinationPath '${archivePath.replaceAll("'", "''")}' -Force`,
    ],
    { encoding: "utf8", windowsHide: true },
  );
  assert.equal(psRes.status, 0, psRes.stderr || tarRes.stderr);
}

test("resolveDoudouHome matches Rust AppData priority across OSes", () => {
  assert.equal(
    resolveDoudouHome({
      platform: "win32",
      env: { LOCALAPPDATA: "C:\\Users\\demo\\AppData\\Local" },
      home: "C:\\Users\\demo",
    }),
    path.resolve("C:\\Users\\demo\\AppData\\Local", "doudou"),
  );
  assert.equal(
    resolveDoudouHome({
      platform: "darwin",
      env: {},
      home: "/Users/demo",
    }),
    path.resolve("/Users/demo", "Library", "Application Support", "doudou"),
  );
  assert.equal(
    resolveDoudouHome({
      platform: "linux",
      env: { XDG_DATA_HOME: "/tmp/xdg" },
      home: "/home/demo",
    }),
    path.resolve("/tmp/xdg", "doudou"),
  );
  assert.equal(
    resolveDoudouHome({
      explicit: "/custom/home",
      env: { DOUDOU_HOME: "/env/home" },
      platform: "linux",
      home: "/home/demo",
    }),
    path.resolve("/custom/home"),
  );
});

test("parseLauncherOptions extracts --skill-dir while forwarding --home", () => {
  const parsed = parseLauncherOptions([
    "--skill-dir",
    "/tmp/skill",
    "--home",
    "/tmp/home",
    "doctor",
    "--launch-probe",
  ]);
  assert.equal(parsed.skillDirectory, "/tmp/skill");
  assert.equal(parsed.homeDirectory, "/tmp/home");
  assert.deepEqual(parsed.forwarded, ["--home", "/tmp/home", "doctor", "--launch-probe"]);
  assert.equal(firstCommand(parsed.forwarded), "doctor");

  assert.equal(
    resolveSkillDirectory({ env: { DOUDOU_AGENT_HOME: "/tmp/agent" } }),
    path.resolve("/tmp/agent", "skills", "doudou"),
  );

  // Arguments after `--` must be forwarded verbatim without launcher flag parsing.
  const afterSep = parseLauncherOptions(["cli", "search", "--", "--skill-dir", "--home"]);
  assert.equal(afterSep.skillDirectory, undefined);
  assert.equal(afterSep.homeDirectory, undefined);
  assert.deepEqual(afterSep.forwarded, ["cli", "search", "--", "--skill-dir", "--home"]);
  assert.equal(firstCommand(afterSep.forwarded), "cli");
});

test("ensureSkill installs atomically, is idempotent, and protects unmanaged targets", async () => {
  const temp = makeTempDir("doudou-skill-test-");
  try {
    const target = path.join(temp, "skills", "doudou");
    const first = await ensureSkill({ packageRoot, target });
    assert.equal(first.status, "installed");
    assert.ok(fs.existsSync(path.join(target, "SKILL.md")));
    assert.ok(fs.existsSync(path.join(target, "agents", "openai.yaml")));
    assert.ok(fs.existsSync(path.join(target, INSTALL_STAMP)));

    const second = await ensureSkill({ packageRoot, target });
    assert.equal(second.status, "current");

    const unmanaged = path.join(temp, "unmanaged");
    fs.mkdirSync(unmanaged, { recursive: true });
    fs.writeFileSync(path.join(unmanaged, "custom.txt"), "do not overwrite\n");
    await assert.rejects(() => ensureSkill({ packageRoot, target: unmanaged }), /not a matching managed/);
  } finally {
    fs.rmSync(temp, { recursive: true, force: true });
  }
});

test("ensureBinary downloads, verifies SHA-256, caches, and rejects tampered archives", async () => {
  const temp = makeTempDir("doudou-bin-test-");
  const spec = resolvePlatformSpec();
  const version = "0.1.0";
  const archiveFile = assetName(version, spec);

  const srcDir = path.join(temp, "src");
  fs.mkdirSync(srcDir, { recursive: true });
  const fakePayload = "fake-rust-binary-payload-v0.1.0";
  fs.writeFileSync(path.join(srcDir, spec.bin), fakePayload);

  const archivePath = path.join(temp, archiveFile);
  createArchive(srcDir, spec.bin, archivePath, spec.ext);
  const archiveBytes = fs.readFileSync(archivePath);
  const goodHash = crypto.createHash("sha256").update(archiveBytes).digest("hex");

  assert.equal(parseChecksum(`${goodHash}  ${archiveFile}\n`, archiveFile), goodHash);

  let mode = "valid";
  let hits = 0;
  const server = http.createServer((req, res) => {
    hits += 1;
    if (req.url === "/SHA256SUMS.txt") {
      const digest = mode === "valid" ? goodHash : "0".repeat(64);
      res.writeHead(200, { "content-type": "text/plain" });
      res.end(`${digest}  ${archiveFile}\n`);
      return;
    }
    if (req.url === `/${archiveFile}`) {
      res.writeHead(200, { "content-type": "application/octet-stream" });
      res.end(archiveBytes);
      return;
    }
    res.writeHead(404);
    res.end("not found");
  });

  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address();
  const baseUrl = `http://127.0.0.1:${port}`;

  try {
    // 1. Tampered checksum must fail closed
    mode = "bad";
    const badHome = path.join(temp, "bad-home");
    await assert.rejects(
      () =>
        ensureBinary({
          version,
          doudouHome: badHome,
          env: { DOUDOU_RELEASE_BASE_URL: baseUrl },
        }),
      (err) => err.code === "BINARY_CHECKSUM_MISMATCH",
    );

    // 2. Valid checksum downloads and extracts
    mode = "valid";
    hits = 0;
    const goodHome = path.join(temp, "good-home");
    const first = await ensureBinary({
      version,
      doudouHome: goodHome,
      env: { DOUDOU_RELEASE_BASE_URL: baseUrl },
    });
    assert.equal(first.source, "downloaded");
    assert.equal(fs.readFileSync(first.path, "utf8"), fakePayload);
    assert.equal(hits, 2);

    // 3. Second call reuses cache with zero network requests
    const second = await ensureBinary({
      version,
      doudouHome: goodHome,
      env: { DOUDOU_RELEASE_BASE_URL: baseUrl },
    });
    assert.equal(second.source, "cache");
    assert.equal(second.path, first.path);
    assert.equal(hits, 2);
  } finally {
    server.close();
    fs.rmSync(temp, { recursive: true, force: true });
  }
});

test("launcher CLI prints version cleanly even when skill directory conflicts", () => {
  const temp = makeTempDir("doudou-cli-launcher-");
  try {
    const skillDir = path.join(temp, "skill");
    const homeDir = path.join(temp, "home");
    fs.mkdirSync(skillDir, { recursive: true });
    fs.writeFileSync(path.join(skillDir, "SKILL.md"), "user custom skill\n", "utf8");
    const res = spawnSync(
      process.execPath,
      [
        path.join(packageRoot, "npm", "bin", "doudou.mjs"),
        "--skill-dir",
        skillDir,
        "--version",
      ],
      {
        encoding: "utf8",
        env: { ...process.env, DOUDOU_HOME: homeDir },
        windowsHide: true,
      },
    );
    assert.equal(res.status, 0, res.stderr);
    assert.match(res.stdout.trim(), /^doudou \d+\.\d+\.\d+/);
    assert.equal(fs.readFileSync(path.join(skillDir, "SKILL.md"), "utf8"), "user custom skill\n");
  } finally {
    fs.rmSync(temp, { recursive: true, force: true });
  }
});

test("uninstall removes cached binary sha256 sidecars and empty versioned bin directories", () => {
  const temp = fs.mkdtempSync(path.join(os.tmpdir(), "doudou-uninstall-sha-"));
  try {
    const homeDir = path.join(temp, "home");
    const verDir = path.join(homeDir, "bin", "v0.2.2");
    fs.mkdirSync(verDir, { recursive: true });
    const binPath = path.join(verDir, process.platform === "win32" ? "doudou.exe" : "doudou");
    fs.writeFileSync(binPath, "stub", "utf8");
    fs.writeFileSync(`${binPath}.sha256`, "deadbeef\n", "utf8");

    const result = runUninstall({
      doudouHome: homeDir,
      target: path.join(temp, "skills", "doudou"),
      packageRoot: path.join(temp, "pkg"),
      cachedBin: null,
      platform: process.platform,
    });
    assert.equal(result.binaries_removed, true);
    assert.equal(fs.existsSync(verDir), false);
    assert.equal(fs.existsSync(path.join(homeDir, "bin")), false);
  } finally {
    fs.rmSync(temp, { recursive: true, force: true });
  }
});

test("uninstall keeps binaries when a registered broker stays alive", () => {
  const temp = fs.mkdtempSync(path.join(os.tmpdir(), "doudou-uninstall-live-broker-"));
  try {
    const homeDir = path.join(temp, "home");
    const verDir = path.join(homeDir, "bin", "v0.2.1");
    const brokersDir = path.join(homeDir, "brokers");
    fs.mkdirSync(verDir, { recursive: true });
    fs.mkdirSync(brokersDir, { recursive: true });
    const oldBin = path.join(verDir, process.platform === "win32" ? "doudou.exe" : "doudou");
    fs.writeFileSync(oldBin, "not-an-executable", "utf8");
    fs.writeFileSync(
      path.join(brokersDir, "live.json"),
      JSON.stringify({ pid: process.pid, profile_id: "default", executable: oldBin }),
      "utf8",
    );

    assert.throws(
      () =>
        runUninstall({
          doudouHome: homeDir,
          target: path.join(temp, "skills", "doudou"),
          packageRoot: path.join(temp, "pkg"),
          cachedBin: path.join(homeDir, "bin", "v0.2.2", "doudou.exe"),
          platform: process.platform,
        }),
      (err) => err?.code === "BROKER_STOP_FAILED",
    );
    assert.equal(fs.existsSync(oldBin), true);
  } finally {
    fs.rmSync(temp, { recursive: true, force: true });
  }
});

test("compareSemver orders prereleases below their corresponding stable release", () => {
  assert.ok(compareSemver("1.2.3", "1.2.3-rc.1") > 0);
  assert.ok(compareSemver("1.2.3-rc.1", "1.2.3") < 0);
  assert.ok(compareSemver("1.2.3-rc.10", "1.2.3-rc.2") > 0);
  assert.equal(compareSemver("1.2.3+build.1", "1.2.3+build.2"), 0);
  assert.equal(isValidSemver("0.5.1"), true);
  assert.equal(isValidSemver("0.5.1-rc.1+build.2"), true);
  assert.equal(isValidSemver("0.5.1 & calc.exe"), false);
  assert.throws(() => runNpmSync(["install", "-g", "@follenfang/doudou@0.5.1&calc"]), /unsafe arguments/);
});

test("cachedBinaryPath isolates architectures and uninstall cleans target subdirectories", () => {
  const armSpec = resolvePlatformSpec("darwin", "arm64");
  const x64Spec = resolvePlatformSpec("darwin", "x64");
  const temp = fs.mkdtempSync(path.join(os.tmpdir(), "doudou-arch-cache-"));
  try {
    const homeDir = path.join(temp, "home");
    const armBin = cachedBinaryPath(homeDir, "0.2.2", armSpec);
    const x64Bin = cachedBinaryPath(homeDir, "0.2.2", x64Spec);
    assert.notEqual(armBin, x64Bin);
    assert.ok(armBin.includes(armSpec.target));
    assert.ok(x64Bin.includes(x64Spec.target));

    fs.mkdirSync(path.dirname(armBin), { recursive: true });
    fs.writeFileSync(armBin, "arm", "utf8");
    fs.writeFileSync(`${armBin}.sha256`, "abc\n", "utf8");

    const res = runUninstall({
      doudouHome: homeDir,
      target: path.join(temp, "skills", "doudou"),
      packageRoot: path.join(temp, "pkg"),
      cachedBin: armBin,
      platform: process.platform,
    });
    assert.equal(res.binaries_removed, true);
    assert.equal(fs.existsSync(path.join(homeDir, "bin")), false);
  } finally {
    fs.rmSync(temp, { recursive: true, force: true });
  }
});

test("uninstall keeps binaries when a broker registration file is corrupt", () => {
  const temp = fs.mkdtempSync(path.join(os.tmpdir(), "doudou-uninstall-corrupt-broker-"));
  try {
    const homeDir = path.join(temp, "home");
    const spec = resolvePlatformSpec();
    const binPath = cachedBinaryPath(homeDir, "0.2.2", spec);
    const brokersDir = path.join(homeDir, "brokers");
    fs.mkdirSync(path.dirname(binPath), { recursive: true });
    fs.mkdirSync(brokersDir, { recursive: true });
    fs.writeFileSync(binPath, "stub", "utf8");
    const corruptFile = path.join(brokersDir, "corrupt.json");
    fs.writeFileSync(corruptFile, "{bad json", "utf8");

    assert.throws(
      () =>
        runUninstall({
          doudouHome: homeDir,
          target: path.join(temp, "skills", "doudou"),
          packageRoot: path.join(temp, "pkg"),
          cachedBin: binPath,
          platform: process.platform,
        }),
      (err) =>
        err?.code === "BROKER_STOP_FAILED" &&
        Array.isArray(err?.details?.unreadable_registrations) &&
        err.details.unreadable_registrations.some((item) => item.file === corruptFile),
    );
    assert.equal(fs.existsSync(binPath), true);
  } finally {
    fs.rmSync(temp, { recursive: true, force: true });
  }
});

test("ensureSkill removes deprecated managed files when upgrading even if remaining files are unchanged", async () => {
  const temp = fs.mkdtempSync(path.join(os.tmpdir(), "doudou-skill-prune-"));
  try {
    const target = path.join(temp, "skill");
    const first = await ensureSkill({ packageRoot, target });
    assert.equal(first.status, "installed");

    // Simulate an older version that managed an extra file now removed in the newer manifest.
    const oldManagedFile = path.join(target, "references", "deprecated-note.md");
    fs.mkdirSync(path.dirname(oldManagedFile), { recursive: true });
    fs.writeFileSync(oldManagedFile, "old managed doc\n", "utf8");
    const stampPath = path.join(target, INSTALL_STAMP);
    const stamp = JSON.parse(fs.readFileSync(stampPath, "utf8"));
    stamp.package_version = "0.0.1";
    stamp.managed_files = [...stamp.managed_files, "references/deprecated-note.md"];
    fs.writeFileSync(stampPath, JSON.stringify(stamp, null, 2), "utf8");

    const upgraded = await ensureSkill({ packageRoot, target });
    assert.equal(upgraded.status, "updated");
    assert.equal(fs.existsSync(oldManagedFile), false);
  } finally {
    fs.rmSync(temp, { recursive: true, force: true });
  }
});

test("launcher CLI handles uninstall --help without installing skill or binary", () => {
  const temp = makeTempDir("doudou-uninstall-help-");
  try {
    const skillDir = path.join(temp, "skill");
    const homeDir = path.join(temp, "home");
    const res = spawnSync(
      process.execPath,
      [
        path.join(packageRoot, "npm", "bin", "doudou.mjs"),
        "--skill-dir",
        skillDir,
        "uninstall",
        "--help",
      ],
      {
        encoding: "utf8",
        env: { ...process.env, DOUDOU_HOME: homeDir },
        windowsHide: true,
      },
    );
    assert.equal(res.status, 0, res.stderr);
    assert.match(res.stdout, /Usage: doudou uninstall/);
    assert.equal(fs.existsSync(skillDir), false);
    assert.equal(fs.existsSync(homeDir), false);
  } finally {
    fs.rmSync(temp, { recursive: true, force: true });
  }
});

test("launcher CLI rejects missing --data-root value before uninstall and prints update --help despite skill conflict", () => {
  const temp = makeTempDir("doudou-uninstall-missing-val-");
  try {
    const skillDir = path.join(temp, "skill");
    const homeDir = path.join(temp, "home");
    fs.mkdirSync(skillDir, { recursive: true });
    fs.writeFileSync(path.join(skillDir, "SKILL.md"), "custom\n", "utf8");

    const uninstallRes = spawnSync(
      process.execPath,
      [
        path.join(packageRoot, "npm", "bin", "doudou.mjs"),
        "--skill-dir",
        skillDir,
        "uninstall",
        "--data-root",
        "-h",
      ],
      {
        encoding: "utf8",
        env: { ...process.env, DOUDOU_HOME: homeDir },
        windowsHide: true,
      },
    );
    assert.equal(uninstallRes.status, 2);
    assert.match(uninstallRes.stderr, /LAUNCHER_ARGUMENT_INVALID/);
    assert.equal(fs.existsSync(path.join(skillDir, "SKILL.md")), true);

    const updateHelp = spawnSync(
      process.execPath,
      [
        path.join(packageRoot, "npm", "bin", "doudou.mjs"),
        "--skill-dir",
        skillDir,
        "update",
        "--help",
      ],
      {
        encoding: "utf8",
        env: { ...process.env, DOUDOU_HOME: homeDir },
        windowsHide: true,
      },
    );
    assert.equal(updateHelp.status, 0, updateHelp.stderr);
    assert.match(updateHelp.stdout, /Usage: doudou update/);
  } finally {
    fs.rmSync(temp, { recursive: true, force: true });
  }
});

test("ensureSkill installs into a pre-created empty directory but still rejects non-empty unmanaged directories", async () => {
  const temp = fs.mkdtempSync(path.join(os.tmpdir(), "doudou-empty-skill-dir-"));
  try {
    const emptyTarget = path.join(temp, "precreated-empty");
    fs.mkdirSync(emptyTarget, { recursive: true });
    const installed = await ensureSkill({ packageRoot, target: emptyTarget });
    assert.equal(installed.status, "installed");
    assert.ok(fs.existsSync(path.join(emptyTarget, "SKILL.md")));

    const nonEmptyTarget = path.join(temp, "non-empty-unmanaged");
    fs.mkdirSync(nonEmptyTarget, { recursive: true });
    fs.writeFileSync(path.join(nonEmptyTarget, "notes.txt"), "keep me", "utf8");
    await assert.rejects(
      () => ensureSkill({ packageRoot, target: nonEmptyTarget }),
      /not a matching managed doudou Skill/,
    );
  } finally {
    fs.rmSync(temp, { recursive: true, force: true });
  }
});

test("launcher supports -version flag and attempts Skill install on doctor while warning instead of failing on conflict", () => {
  const temp = fs.mkdtempSync(path.join(os.tmpdir(), "doudou-r23-launcher-"));
  try {
    const pkg = JSON.parse(fs.readFileSync(path.join(packageRoot, "package.json"), "utf8"));
    const homeDir = path.join(temp, "home");
    const skillDir = path.join(temp, "skill-fresh");
    const ver = spawnSync(
      process.execPath,
      [path.join(packageRoot, "npm", "bin", "doudou.mjs"), "--skill-dir", skillDir, "-version"],
      {
        encoding: "utf8",
        env: { ...process.env, DOUDOU_HOME: homeDir },
        windowsHide: true,
      },
    );
    assert.equal(ver.status, 0, ver.stderr);
    assert.equal(ver.stdout.trim(), `doudou ${pkg.version}`);
    assert.equal(fs.existsSync(skillDir), false, "-version must not install Skill");

    const binPath = cachedBinaryPath(homeDir, pkg.version, resolvePlatformSpec());
    fs.mkdirSync(path.dirname(binPath), { recursive: true });
    // Use the compiled workspace release binary if available; otherwise skip binary exec check.
    const releaseBin = path.join(
      packageRoot,
      "target",
      "release",
      process.platform === "win32" ? "doudou.exe" : "doudou",
    );
    if (fs.existsSync(releaseBin)) {
      fs.copyFileSync(releaseBin, binPath);
      const docFresh = spawnSync(
        process.execPath,
        [path.join(packageRoot, "npm", "bin", "doudou.mjs"), "--skill-dir", skillDir, "doctor"],
        {
          encoding: "utf8",
          env: { ...process.env, DOUDOU_HOME: homeDir },
          windowsHide: true,
        },
      );
      assert.equal(docFresh.status, 0, docFresh.stderr);
      assert.ok(fs.existsSync(path.join(skillDir, "SKILL.md")), "doctor should install Skill");

      const conflictSkill = path.join(temp, "skill-conflict");
      fs.mkdirSync(conflictSkill, { recursive: true });
      fs.writeFileSync(path.join(conflictSkill, "custom.txt"), "user file", "utf8");
      const docConflict = spawnSync(
        process.execPath,
        [
          path.join(packageRoot, "npm", "bin", "doudou.mjs"),
          "--skill-dir",
          conflictSkill,
          "doctor",
        ],
        {
          encoding: "utf8",
          env: { ...process.env, DOUDOU_HOME: homeDir },
          windowsHide: true,
        },
      );
      assert.equal(docConflict.status, 0, docConflict.stderr);
      assert.match(docConflict.stderr, /"event":"warning"/);
      assert.match(docConflict.stderr, /SKILL_INSTALL_FAILED/);
    }

    // Leading `--chrome-flags` must not hide `-version`, `update --help`, or `doctor` command detection
    const verWithFlags = spawnSync(
      process.execPath,
      [
        path.join(packageRoot, "npm", "bin", "doudou.mjs"),
        "--skill-dir",
        path.join(temp, "unused-skill"),
        "--chrome-flags",
        "--no-sandbox",
        "-version",
      ],
      {
        encoding: "utf8",
        env: { ...process.env, DOUDOU_HOME: homeDir },
        windowsHide: true,
      },
    );
    assert.equal(verWithFlags.status, 0, verWithFlags.stderr);
    assert.equal(verWithFlags.stdout.trim(), `doudou ${pkg.version}`);

    const updateHelpWithFlags = spawnSync(
      process.execPath,
      [
        path.join(packageRoot, "npm", "bin", "doudou.mjs"),
        "--chrome-flags=--no-sandbox",
        "update",
        "--help",
      ],
      {
        encoding: "utf8",
        env: { ...process.env, DOUDOU_HOME: homeDir },
        windowsHide: true,
      },
    );
    assert.equal(updateHelpWithFlags.status, 0, updateHelpWithFlags.stderr);
    assert.match(updateHelpWithFlags.stdout, /Usage: doudou update/);
  } finally {
    fs.rmSync(temp, { recursive: true, force: true });
  }
});
