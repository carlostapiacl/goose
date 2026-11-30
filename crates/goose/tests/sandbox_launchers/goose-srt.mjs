#!/usr/bin/env node
// Adapter between goose's GOOSE_SANDBOX_COMMAND contract and srt (@anthropic-ai/sandbox-runtime).
//
//   GOOSE_SANDBOX_COMMAND:        ["/abs/goose-srt.mjs"]
//   GOOSE_SANDBOX_STATUS_COMMAND: ["/abs/goose-srt.mjs", "--status"]
//
// srt takes its policy from a settings file, not flags, so this script writes one per run:
// the user's base settings (GOOSE_SRT_SETTINGS, default ~/.srt-settings.json, optional),
// plus write access to GOOSE_SANDBOX_CWD, plus every path in GOOSE_SANDBOX_READONLY as
// denyWrite. Network, read denials and extra writable paths (temp, build caches) stay in the
// base settings. Any error exits 125 without running the command.
import { spawnSync } from 'node:child_process';
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { delimiter, isAbsolute, join } from 'node:path';
import { homedir, tmpdir } from 'node:os';

const fail = (message) => {
  process.stderr.write(`goose-srt: ${message}\n`);
  process.exit(125);
};

const cwd = process.env.GOOSE_SANDBOX_CWD;
if (!cwd) fail('GOOSE_SANDBOX_CWD is not set');
const readonly = (process.env.GOOSE_SANDBOX_READONLY ?? '').split(delimiter).filter(Boolean);
if (readonly.length === 0) fail('GOOSE_SANDBOX_READONLY is empty');

const status = process.argv[2] === '--status';
const argv = status ? ['true'] : process.argv.slice(2);
if (argv.length === 0) fail('no command given');

// Only the default location may be absent: a named settings file that is missing would
// silently drop the user's restrictions.
const explicitBase = process.env.GOOSE_SRT_SETTINGS;
const basePath = explicitBase ?? join(homedir(), '.srt-settings.json');
let base = {};
if (explicitBase || existsSync(basePath)) {
  try {
    base = JSON.parse(readFileSync(basePath, 'utf8'));
  } catch (error) {
    fail(`cannot read ${basePath}: ${error.message}`);
  }
}
if (typeof base !== 'object' || base === null || Array.isArray(base)) {
  fail(`${basePath} must hold a JSON object`);
}

// Resolved without relative PATH entries, so the workspace cannot supply its own srt.
const srt = (process.env.PATH ?? '')
  .split(delimiter)
  .filter(isAbsolute)
  .map((dir) => join(dir, 'srt'))
  .find((candidate) => existsSync(candidate));
if (!srt) fail('srt is not on PATH');

const fs = base.filesystem ?? {};
const settings = {
  ...base,
  network: { allowedDomains: [], deniedDomains: [], ...base.network },
  filesystem: {
    denyRead: fs.denyRead ?? [],
    allowRead: fs.allowRead ?? [],
    allowWrite: [...new Set([...(fs.allowWrite ?? []), cwd])],
    denyWrite: [...new Set([...(fs.denyWrite ?? []), ...readonly, basePath])],
  },
};

const dir = mkdtempSync(join(tmpdir(), 'goose-srt-'));
const file = join(dir, 'settings.json');
writeFileSync(file, JSON.stringify(settings));

const run = spawnSync(srt, ['--settings', file, '--', ...argv], { stdio: status ? 'ignore' : 'inherit' });
rmSync(dir, { recursive: true, force: true });
if (run.error) fail(`cannot start srt: ${run.error.message}`);

if (status) {
  const engine = process.platform === 'darwin' ? 'srt (seatbelt)' : `srt (${process.platform})`;
  process.stdout.write(JSON.stringify({ active: run.status === 0, engine }) + '\n');
  process.exit(run.status === 0 ? 0 : 1);
}
process.exit(run.status ?? 1);
