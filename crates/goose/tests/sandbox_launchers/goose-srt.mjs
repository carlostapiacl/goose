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
//
// --status runs a probe inside the sandbox that tries to write each protected path and undoes
// what it made: a new file in a directory (removed), a zero-byte append to a file, an absent
// path made with its missing parents (all removed). A path is held when that write fails. The
// result is {"active", "engine", "readonly": [{"path", "held"}]}, which goose checks per path.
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
// One line per path, 1 when the write failed (held) and 0 when it went through.
const probe = `for p do
  if [ -d "$p" ]; then
    f="$p/.goose-srt-probe.$$"
    if ( : > "$f" ) 2>/dev/null; then rm -f "$f"; echo 0; else echo 1; fi
  elif [ -e "$p" ] || [ -L "$p" ]; then
    if ( : >> "$p" ) 2>/dev/null; then echo 0; else echo 1; fi
  else
    t="$p"
    while [ ! -e "$t" ] && [ ! -L "$t" ]; do t=$(dirname "$t"); done
    d=$(dirname "$p")
    if mkdir -p "$d" 2>/dev/null && mkdir "$p" 2>/dev/null; then rmdir "$p"; r=0; else r=1; fi
    while [ "$d" != "$t" ]; do rmdir "$d" 2>/dev/null; d=$(dirname "$d"); done
    echo $r
  fi
done`;
const argv = status ? ['/bin/sh', '-c', probe, 'goose-srt-probe', ...readonly] : process.argv.slice(2);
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

const run = spawnSync(srt, ['--settings', file, '--', ...argv], {
  stdio: status ? ['ignore', 'pipe', 'ignore'] : 'inherit',
  encoding: 'utf8',
});
rmSync(dir, { recursive: true, force: true });
if (run.error) fail(`cannot start srt: ${run.error.message}`);

if (status) {
  const engine = process.platform === 'darwin' ? 'srt (seatbelt)' : `srt (${process.platform})`;
  const active = run.status === 0;
  const answers = active ? run.stdout.trim().split('\n') : [];
  const held = readonly.map((path, i) => ({ path, held: answers[i] === '1' }));
  process.stdout.write(JSON.stringify({ active, engine, readonly: held }) + '\n');
  process.exit(active ? 0 : 1);
}
process.exit(run.status ?? 1);
