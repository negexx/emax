#!/usr/bin/env node
// edit-scope — PreToolUse guard for Edit / Write / NotebookEdit.
//
// Hook mode (no arguments): reads the hook's JSON on stdin and denies the call when
//   1. the target is inside the game folder (EMAX_GAME_DIR, or the repo's /game/ and
//      /dumps/) — always, scope or not: the game folder is read-only;
//   2. an edit scope is set and the target is outside every scoped directory.
// CLI mode, used by /freeze and /unfreeze:
//   node .claude/hooks/edit-scope.mjs set <dir> [<dir>...]   scope edits to these dirs
//   node .claude/hooks/edit-scope.mjs clear                   remove the scope
//   node .claude/hooks/edit-scope.mjs show                    print the scope
// The scope lives in .claude/state/edit-scope (gitignored), one absolute dir per line.
// Paths are compared after following symlinks/junctions; UNC/device paths and names ending
// in a dot or space are refused. Any error on the hook path blocks the edit (exit 2).
// Bash commands are not checked: this guards the edit tools, not the shell.

import fs from 'node:fs';
import path from 'node:path';

const projectDir = path.resolve(process.env.CLAUDE_PROJECT_DIR || process.cwd());
const stateFile = path.join(projectDir, '.claude', 'state', 'edit-scope');
const win = process.platform === 'win32';

// Git Bash hands out /c/Users/<user>/... paths; turn them into C:\Users\<user>\... on Windows.
function fromMsys(p) {
  const m = win && /^\/([a-zA-Z])(\/|$)(.*)$/.exec(p);
  return m ? `${m[1].toUpperCase()}:\\${m[3]}` : p;
}

class Unsafe extends Error {}

// Resolve to the real on-disk path: symlinks and junctions followed, 8.3 short names expanded
// (realpath.native → GetFinalPathNameByHandle). The leaf may not exist yet, so resolve the
// nearest existing ancestor and append the rest.
function realish(abs) {
  const tail = [];
  let cur = abs;
  for (;;) {
    try {
      const real = fs.realpathSync.native(cur);
      return tail.length ? path.join(real, ...tail.reverse()) : real;
    } catch (e) {
      if (e.code !== 'ENOENT' && e.code !== 'ENOTDIR') throw e;
      // A dangling symlink or junction also fails realpath with ENOENT, but a write through
      // it lands at its target, not here. Refuse it rather than treat it as a missing name.
      let st = null;
      try {
        st = fs.lstatSync(cur);
      } catch (le) {
        if (le.code !== 'ENOENT' && le.code !== 'ENOTDIR') throw le;
      }
      if (st && st.isSymbolicLink()) throw new Unsafe(`path goes through a dangling link: ${cur}`);
      const parent = path.dirname(cur);
      if (parent === cur) return abs;
      tail.push(path.basename(cur));
      cur = parent;
    }
  }
}

function norm(p, base = projectDir) {
  if (typeof p !== 'string' || p === '') throw new Unsafe('path is not a non-empty string');
  let s = fromMsys(p);
  if (win) {
    s = s.replace(/^\\\\\?\\(?=[a-zA-Z]:)/, ''); // \\?\C:\... → C:\...
    // UNC and device paths (\\server\share, \\?\UNC, \\.\) can alias local drives; the edit
    // tools never need them here.
    if (/^[\\/]{2}/.test(s)) throw new Unsafe(`UNC or device path not allowed: ${p}`);
    // Win32 strips trailing dots and spaces from names, so "game." is "game".
    if (s.split(/[\\/]/).some((seg) => seg !== '.' && seg !== '..' && /[. ]$/.test(seg))) {
      throw new Unsafe(`path segment ends in a dot or space: ${p}`);
    }
  }
  // POSIX resolves ".." after following a symlink (link/.. is the link target's parent),
  // while path.resolve collapses it lexically first, so the two can name different files.
  // The edit tools never need "..": refuse it rather than guess which meaning applies.
  if (s.split(/[\\/]/).includes('..')) throw new Unsafe(`path contains a ".." segment: ${p}`);
  const abs = realish(path.resolve(base, s));
  return win ? abs.toLowerCase() : abs;
}

// Configured directories (the game dirs, EMAX_GAME_DIR, the scope) are the user's own
// settings, not tool input, so they are resolved rather than refused: ".." is allowed and
// links are followed. Returns every reading of the dir (see below); none for a UNC/device dir,
// which no accepted target can be inside, since norm() refuses UNC/device targets.
function normDir(p) {
  let s = fromMsys(p);
  if (win) {
    const bs = String.fromCharCode(92); // a backslash
    s = s.split(bs).join('/');
    if (s.startsWith('//?/') && /^[a-zA-Z]:/.test(s.slice(4))) s = s.slice(4); // //?/C:/... -> C:/...
    if (s.startsWith('//')) return []; // UNC or device path: no accepted target is inside it
    // Win32 strips trailing dots and spaces from each name; match what the OS will open.
    s = s.split('/').map((seg) => (seg === '.' || seg === '..' ? seg : seg.replace(/[. ]+$/, ''))).join('/');
  }
  // Two readings of a "..": Win32 collapses it lexically before touching the disk, POSIX
  // applies it after following the link before it. Keep both; callers treat a game dir as
  // every reading and a scope entry as the overlap of its readings.
  const lexical = realish(path.resolve(projectDir, s));
  const readings = [lexical];
  if (s.split(/[\\/]/).includes('..')) readings.push(resolveStepwise(s));
  return [...new Set(win ? readings.map((r) => r.toLowerCase()) : readings)];
}

// Resolve a path one component at a time, following each link before applying the next
// component, which is how POSIX interprets "link/..".
function resolveStepwise(s) {
  const joined = path.isAbsolute(s) ? s : `${projectDir}${path.sep}${s}`;
  const parts = joined.split(/[\\/]/);
  let cur = win ? `${parts.shift()}${path.sep}` : (parts.shift(), path.sep);
  for (const seg of parts) {
    if (seg === '' || seg === '.') continue;
    if (seg === '..') {
      cur = path.dirname(cur);
      continue;
    }
    const next = path.join(cur, seg);
    try {
      cur = fs.realpathSync.native(next);
    } catch (e) {
      if (e.code !== 'ENOENT' && e.code !== 'ENOTDIR') throw e;
      let st = null;
      try {
        st = fs.lstatSync(next);
      } catch (le) {
        if (le.code !== 'ENOENT' && le.code !== 'ENOTDIR') throw le;
      }
      if (st && st.isSymbolicLink()) throw new Unsafe(`configured path goes through a dangling link: ${next}`);
      cur = next; // does not exist: not a link, so later ".." is lexical from here
    }
  }
  return cur;
}

function isInside(target, dir) {
  const rel = path.relative(dir, target);
  if (rel === '') return true;
  return rel !== '..' && !rel.startsWith('..' + path.sep) && !path.isAbsolute(rel);
}

function readScope() {
  try {
    return fs.readFileSync(stateFile, 'utf8').split(/\r?\n/).map((l) => l.trim()).filter(Boolean);
  } catch (e) {
    if (e.code === 'ENOENT') return [];
    throw e;
  }
}

function deny(reason) {
  process.stdout.write(JSON.stringify({
    hookSpecificOutput: {
      hookEventName: 'PreToolUse',
      permissionDecision: 'deny',
      permissionDecisionReason: reason,
    },
  }));
  process.exit(0);
}

function cli(args) {
  const [cmd, ...dirs] = args;
  if (cmd === 'set') {
    if (dirs.length === 0) {
      console.error('edit-scope set: give at least one directory');
      process.exit(1);
    }
    const abs = dirs.map((d) => path.resolve(projectDir, fromMsys(d)));
    const missing = abs.filter((d) => !fs.existsSync(d) || !fs.statSync(d).isDirectory());
    if (missing.length) {
      console.error(`edit-scope set: not a directory: ${missing.join(', ')}`);
      process.exit(1);
    }
    fs.mkdirSync(path.dirname(stateFile), { recursive: true });
    fs.writeFileSync(stateFile, abs.join('\n') + '\n');
    console.log(`Edits are limited to:\n${abs.map((d) => `  ${d}`).join('\n')}`);
  } else if (cmd === 'clear') {
    fs.rmSync(stateFile, { force: true });
    console.log('Edit scope cleared: edits are allowed anywhere except the game folder.');
  } else if (cmd === 'show') {
    const scope = readScope();
    console.log(scope.length ? `Edits are limited to:\n${scope.map((d) => `  ${d}`).join('\n')}` : 'No edit scope set.');
  } else {
    console.error('usage: edit-scope.mjs [set <dir>... | clear | show]');
    process.exit(1);
  }
}

// Fail closed: any error on the hook path blocks the edit (exit 2). A plain uncaught
// exception would exit 1, which Claude Code treats as non-blocking.
function hook(raw) {
  try {
    check(raw);
  } catch (e) {
    console.error(`edit-scope: edit blocked: ${e instanceof Unsafe ? e.message : `guard error: ${e.message}`}`);
    process.exit(2);
  }
}

function check(raw) {
  let input;
  try {
    input = JSON.parse(raw);
  } catch {
    throw new Unsafe('could not parse hook input');
  }
  if (input === null || typeof input !== 'object') throw new Unsafe('hook input is not an object');
  const ti = input.tool_input ?? {};
  if (typeof ti !== 'object') throw new Unsafe('tool_input is not an object');
  const file = ti.file_path ?? ti.notebook_path;
  if (file === undefined || file === null) process.exit(0);
  const base = typeof input.cwd === 'string' && input.cwd ? path.resolve(fromMsys(input.cwd)) : projectDir;
  const target = norm(file, base);

  const gameDirs = [...normDir('game'), ...normDir('dumps')];
  if (process.env.EMAX_GAME_DIR) gameDirs.push(...normDir(process.env.EMAX_GAME_DIR));
  if (gameDirs.some((d) => isInside(target, d))) {
    deny(`edit-scope: ${file} is inside the game folder, which is read-only. Writes go through the copy-on-write overlay, never the edit tools.`);
  }

  const scope = readScope();
  // A scope entry admits a target only inside every reading of it; an unusable entry (no
  // readings) admits nothing, so a bad scope blocks rather than opens.
  const admits = (d) => {
    const readings = normDir(d);
    return readings.length > 0 && readings.every((r) => isInside(target, r));
  };
  if (scope.length && !scope.some(admits)) {
    deny(`edit-scope: ${file} is outside the edit scope (${scope.join(', ')}). Stay inside the scope, or ask the user to run /unfreeze or widen it with /freeze.`);
  }
  process.exit(0);
}

const args = process.argv.slice(2);
if (args.length) {
  cli(args);
} else {
  let raw = '';
  process.stdin.setEncoding('utf8');
  process.stdin.on('data', (c) => { raw += c; });
  process.stdin.on('end', () => hook(raw));
}
