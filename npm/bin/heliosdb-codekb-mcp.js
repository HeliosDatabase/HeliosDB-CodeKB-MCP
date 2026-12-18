#!/usr/bin/env node
"use strict";

const { spawnSync } = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");

function parseGlibcVersion() {
  try {
    if (typeof process.report?.getReport === "function") {
      const report = process.report.getReport();
      const raw = report?.header?.glibcVersionRuntime;
      if (typeof raw === "string") {
        const [maj, min] = raw.split(".").map((n) => Number.parseInt(n, 10));
        if (Number.isFinite(maj) && Number.isFinite(min)) {
          return { maj, min };
        }
      }
    }
  } catch {
    // Best-effort glibc check; fall through to default order.
  }
  return null;
}

function candidatePackages() {
  const key = `${process.platform}:${process.arch}`;
  switch (key) {
    case "linux:x64": {
      const glibc = parseGlibcVersion();
      const preferManylinux =
        glibc !== null && (glibc.maj < 2 || (glibc.maj === 2 && glibc.min < 38));
      return preferManylinux
        ? ["@heliosdb/codekb-mcp-linux-x64-manylinux", "@heliosdb/codekb-mcp-linux-x64"]
        : ["@heliosdb/codekb-mcp-linux-x64", "@heliosdb/codekb-mcp-linux-x64-manylinux"];
    }
    case "linux:arm64":
      return ["@heliosdb/codekb-mcp-linux-arm64"];
    case "darwin:arm64":
      return ["@heliosdb/codekb-mcp-darwin-arm64"];
    case "darwin:x64":
      return ["@heliosdb/codekb-mcp-darwin-x64"];
    default:
      return [];
  }
}

function resolvePlatformBinary() {
  if (process.env.HELIOSDB_CODEKB_BIN) {
    return process.env.HELIOSDB_CODEKB_BIN;
  }

  const binName = process.platform === "win32" ? "heliosdb-codekb-mcp.exe" : "heliosdb-codekb-mcp";
  for (const pkg of candidatePackages()) {
    try {
      const pkgJsonPath = require.resolve(`${pkg}/package.json`);
      const candidate = path.join(path.dirname(pkgJsonPath), "bin", binName);
      if (fs.existsSync(candidate)) {
        return candidate;
      }
    } catch {
      // Optional dependency for another platform/libc or not installed.
    }
  }

  return "heliosdb-codekb-mcp";
}

const binary = resolvePlatformBinary();
const res = spawnSync(binary, process.argv.slice(2), { stdio: "inherit" });

if (res.error) {
  if (res.error.code === "ENOENT") {
    console.error(
      `heliosdb-codekb-mcp: no prebuilt platform binary found for ${process.platform}/${process.arch}. ` +
        `Install via cargo (\`cargo install heliosdb-codekb-mcp --locked\`) or set HELIOSDB_CODEKB_BIN.`
    );
  } else {
    console.error(`heliosdb-codekb-mcp: failed to launch ${binary}: ${res.error.message}`);
  }
  process.exit(1);
}

if (res.signal) {
  process.kill(process.pid, res.signal);
  process.exit(1);
}

process.exit(res.status ?? 1);
