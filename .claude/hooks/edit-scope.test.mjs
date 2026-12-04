// Tests for edit-scope.mjs. Run: node --test .claude/hooks/
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const script = path.join(path.dirname(fileURLToPath(import.meta.url)), 'edit-scope.mjs');

function project() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'edit-scope-'));
  fs.mkdirSync(path.join(dir, 'crates', 'emax-shader', 'src'), { recursive: true });
  fs.mkdirSync(path.join(dir, 'crates', 'emax-gpu'), { recursive: true });
  return dir;
}

function run(dir, { args = [], input, env = {} } = {}) {
  const r = spawnSync(process.execPath, [script, ...args], {
    input: input === undefined ? undefined : typeof input === 'string' ? input : JSON.stringify(input),
    env: { ...process.env, EMAX_GAME_DIR: '', ...env, CLAUDE_PROJECT_DIR: dir },
    encoding: 'utf8',
  });
  return r;
}

function edit(dir, file, env) {
  const r = run(dir, { input: { tool_name: 'Edit', cwd: dir, tool_input: { file_path: file } }, env });
  const out = r.stdout ? JSON.parse(r.stdout) : null;
  return { code: r.status, denied: out?.hookSpecificOutput?.permissionDecision === 'deny', out };
}

test('no scope: edits anywhere in the repo are allowed', () => {
  const d = project();
  assert.equal(edit(d, path.join(d, 'crates', 'emax-gpu', 'lib.rs')).denied, false);
});

test('scope set: inside allowed, outside denied, sibling-prefix denied', () => {
  const d = project();
  assert.equal(run(d, { args: ['set', 'crates/emax-shader'] }).status, 0);
  assert.equal(edit(d, path.join(d, 'crates', 'emax-shader', 'src', 'ir.rs')).denied, false);
  assert.equal(edit(d, path.join(d, 'crates', 'emax-gpu', 'lib.rs')).denied, true);
  // "emax-shader-extra" shares a prefix with the scope but is not inside it.
  assert.equal(edit(d, path.join(d, 'crates', 'emax-shader-extra', 'x.rs')).denied, true);
});

test('a ".." segment is refused, even one that would stay inside the scope', () => {
  const d = project();
  run(d, { args: ['set', 'crates/emax-shader'] });
  const sep = path.sep;
  // Built as raw strings: path.join would collapse the ".." before the hook saw it.
  const raw = (...parts) => parts.join(sep);
  const r1 = run(d, { input: { tool_input: { file_path: raw(d, 'crates', 'emax-shader', '..', 'emax-gpu', 'lib.rs') } } });
  assert.ok(blocked(r1));
  const r2 = run(d, { input: { tool_input: { file_path: raw(d, 'crates', 'emax-shader', 'src', '..', 'a.rs') } } });
  assert.ok(blocked(r2));
  assert.ok(blocked(run(d, { input: { cwd: d, tool_input: { file_path: 'crates/emax-shader/../emax-shader/a.rs' } } })));
});

test('link/.. inside the scope cannot reach the link target\'s parent', (t) => {
  const d = project();
  fs.mkdirSync(path.join(d, 'game', 'nested'), { recursive: true });
  const link = path.join(d, 'crates', 'emax-shader', 'link');
  try {
    fs.symlinkSync(path.join(d, 'game', 'nested'), link, process.platform === 'win32' ? 'junction' : 'dir');
  } catch (e) {
    t.skip(`cannot create links here: ${e.code}`);
    return;
  }
  run(d, { args: ['set', 'crates/emax-shader'] });
  assert.ok(blocked(run(d, { input: { tool_input: { file_path: `${link}${path.sep}..${path.sep}new.txt` } } })));
});

test('relative path resolves against the hook cwd', () => {
  const d = project();
  run(d, { args: ['set', 'crates/emax-shader'] });
  assert.equal(edit(d, 'crates/emax-shader/src/a.rs').denied, false);
  assert.equal(edit(d, 'Cargo.toml').denied, true);
});

test('several scoped dirs', () => {
  const d = project();
  run(d, { args: ['set', 'crates/emax-shader', 'crates/emax-gpu'] });
  assert.equal(edit(d, path.join(d, 'crates', 'emax-gpu', 'lib.rs')).denied, false);
  assert.equal(edit(d, path.join(d, 'Cargo.toml')).denied, true);
});

test('clear removes the scope', () => {
  const d = project();
  run(d, { args: ['set', 'crates/emax-shader'] });
  run(d, { args: ['clear'] });
  assert.equal(edit(d, path.join(d, 'Cargo.toml')).denied, false);
});

test('set refuses a missing directory and keeps no scope', () => {
  const d = project();
  assert.notEqual(run(d, { args: ['set', 'crates/nope'] }).status, 0);
  assert.equal(edit(d, path.join(d, 'Cargo.toml')).denied, false);
});

test('game folder is always denied, with or without a scope', () => {
  const d = project();
  const game = fs.mkdtempSync(path.join(os.tmpdir(), 'edit-scope-game-'));
  assert.equal(edit(d, path.join(game, 'data.bin'), { EMAX_GAME_DIR: game }).denied, true);
  assert.equal(edit(d, path.join(d, 'game', 'x.bin')).denied, true);
  assert.equal(edit(d, path.join(d, 'dumps', 'x.bin')).denied, true);
  run(d, { args: ['set', d] });
  assert.equal(edit(d, path.join(d, 'game', 'x.bin')).denied, true);
});

test('EMAX_GAME_DIR with ".." still protects the folder it names', () => {
  const d = project();
  const title = path.join(path.dirname(d), `private-title-${path.basename(d)}`);
  fs.mkdirSync(title);
  fs.writeFileSync(path.join(title, 'existing.bin'), 'x');
  const env = { EMAX_GAME_DIR: ['..', path.basename(title)].join('/') };
  assert.equal(edit(d, path.join(title, 'existing.bin'), env).denied, true);
  assert.equal(edit(d, path.join(title, 'new.bin'), env).denied, true);
  // Local edits stay allowed with that setting.
  assert.equal(edit(d, path.join(d, 'crates', 'emax-gpu', 'lib.rs'), env).denied, false);
});

test('EMAX_GAME_DIR of link/../title protects both readings of ".."', (t) => {
  const d = project();
  const external = fs.mkdtempSync(path.join(os.tmpdir(), 'edit-scope-ext-'));
  fs.mkdirSync(path.join(external, 'nested'));
  fs.mkdirSync(path.join(external, 'title'));
  fs.mkdirSync(path.join(d, 'title'));
  try {
    fs.symlinkSync(path.join(external, 'nested'), path.join(d, 'link'), process.platform === 'win32' ? 'junction' : 'dir');
  } catch (e) {
    t.skip(`cannot create links here: ${e.code}`);
    return;
  }
  const env = { EMAX_GAME_DIR: ['link', '..', 'title'].join('/') };
  // POSIX reading: through the link, external/title.
  assert.equal(edit(d, path.join(external, 'title', 'x.bin'), env).denied, true);
  // Win32 reading: lexical, <repo>/title.
  assert.equal(edit(d, path.join(d, 'title', 'x.bin'), env).denied, true);
  assert.equal(edit(d, path.join(d, 'crates', 'emax-gpu', 'lib.rs'), env).denied, false);
});

test('a scope entry of link/../dir admits only the overlap of both readings', (t) => {
  const d = project();
  const external = fs.mkdtempSync(path.join(os.tmpdir(), 'edit-scope-ext-'));
  fs.mkdirSync(path.join(external, 'nested'));
  fs.mkdirSync(path.join(external, 'work'));
  fs.mkdirSync(path.join(d, 'work'));
  try {
    fs.symlinkSync(path.join(external, 'nested'), path.join(d, 'link'), process.platform === 'win32' ? 'junction' : 'dir');
  } catch (e) {
    t.skip(`cannot create links here: ${e.code}`);
    return;
  }
  // Written straight to the state file: `set` resolves the path lexically before storing it.
  fs.mkdirSync(path.join(d, '.claude', 'state'), { recursive: true });
  fs.writeFileSync(path.join(d, '.claude', 'state', 'edit-scope'), `${d}${path.sep}link${path.sep}..${path.sep}work\n`);
  // The two readings (<repo>/work and external/work) don't overlap, so nothing is admitted.
  assert.equal(edit(d, path.join(d, 'work', 'a.rs')).denied, true);
  assert.equal(edit(d, path.join(external, 'work', 'a.rs')).denied, true);
});

test('a scope given with ".." is resolved, not dropped', () => {
  const d = project();
  run(d, { args: ['set', 'crates/emax-gpu/../emax-shader'] });
  assert.equal(edit(d, path.join(d, 'crates', 'emax-shader', 'a.rs')).denied, false);
  assert.equal(edit(d, path.join(d, 'crates', 'emax-gpu', 'lib.rs')).denied, true);
});

test('notebook_path is checked like file_path', () => {
  const d = project();
  run(d, { args: ['set', 'crates/emax-shader'] });
  const r = run(d, { input: { tool_name: 'NotebookEdit', cwd: d, tool_input: { notebook_path: path.join(d, 'n.ipynb') } } });
  assert.equal(JSON.parse(r.stdout).hookSpecificOutput.permissionDecision, 'deny');
});

test('unparseable input fails closed with exit 2', () => {
  const d = project();
  assert.equal(run(d, { input: 'not json' }).status, 2);
});

test('input without a file path is allowed', () => {
  const d = project();
  run(d, { args: ['set', 'crates/emax-shader'] });
  const r = run(d, { input: { tool_name: 'Edit', cwd: d, tool_input: {} } });
  assert.equal(r.status, 0);
  assert.equal(r.stdout, '');
});

test('names starting with ".." are inside their directory', () => {
  const d = project();
  // Inside the game folder, so denied even though path.relative gives "..hidden".
  assert.equal(edit(d, path.join(d, 'game', '..hidden')).denied, true);
  run(d, { args: ['set', 'crates/emax-shader'] });
  assert.equal(edit(d, path.join(d, 'crates', 'emax-shader', '..n', 'x.rs')).denied, false);
});

function blocked(r) {
  return r.status === 2 || (r.stdout && JSON.parse(r.stdout).hookSpecificOutput?.permissionDecision === 'deny');
}

test('malformed inputs fail closed', () => {
  const d = project();
  for (const input of ['null', '42', JSON.stringify({ tool_input: { file_path: 7 } }), JSON.stringify({ tool_input: { file_path: '' } }), JSON.stringify({ tool_input: 'x' })]) {
    assert.ok(blocked(run(d, { input })), `not blocked: ${input}`);
  }
});

test('unreadable scope state fails closed', () => {
  const d = project();
  fs.mkdirSync(path.join(d, '.claude', 'state', 'edit-scope'), { recursive: true }); // a dir, not a file
  assert.equal(edit(d, path.join(d, 'Cargo.toml')).code, 2);
});

test('links into the game folder or out of the scope are followed', (t) => {
  const d = project();
  fs.mkdirSync(path.join(d, 'game'));
  const type = process.platform === 'win32' ? 'junction' : 'dir';
  try {
    fs.symlinkSync(path.join(d, 'game'), path.join(d, 'link'), type);
    fs.symlinkSync(path.join(d, 'crates', 'emax-gpu'), path.join(d, 'crates', 'emax-shader', 'esc'), type);
  } catch (e) {
    t.skip(`cannot create links here: ${e.code}`);
    return;
  }
  assert.equal(edit(d, path.join(d, 'link', 'x.bin')).denied, true);
  run(d, { args: ['set', 'crates/emax-shader'] });
  assert.equal(edit(d, path.join(d, 'crates', 'emax-shader', 'esc', 'lib.rs')).denied, true);
});

test('a dangling link inside the scope is refused', (t) => {
  const d = project();
  fs.mkdirSync(path.join(d, 'game'));
  const alias = path.join(d, 'crates', 'emax-shader', 'alias.txt');
  try {
    // A file symlink needs privileges on Windows; skip when it can't be made.
    fs.symlinkSync(path.join(d, 'game', 'new.txt'), alias, 'file');
  } catch (e) {
    t.skip(`cannot create a file symlink here: ${e.code}`);
    return;
  }
  run(d, { args: ['set', 'crates/emax-shader'] });
  assert.ok(blocked(run(d, { input: { tool_input: { file_path: alias } } })));
  // Also when the dangling link is a directory component.
  const dirLink = path.join(d, 'crates', 'emax-shader', 'gone');
  fs.symlinkSync(path.join(d, 'game', 'missing-dir'), dirLink, process.platform === 'win32' ? 'junction' : 'dir');
  assert.ok(blocked(run(d, { input: { tool_input: { file_path: path.join(dirLink, 'x.bin') } } })));
});

test('a dangling junction to a missing dir is refused (no symlink privilege needed)', () => {
  const d = project();
  const link = path.join(d, 'crates', 'emax-shader', 'gone');
  fs.symlinkSync(path.join(d, 'game', 'missing-dir'), link, process.platform === 'win32' ? 'junction' : 'dir');
  run(d, { args: ['set', 'crates/emax-shader'] });
  assert.ok(blocked(run(d, { input: { tool_input: { file_path: path.join(link, 'x.bin') } } })));
});

if (process.platform === 'win32') {
  test('windows: \\\\?\\, UNC and trailing dot/space spellings are blocked', () => {
    const d = project();
    assert.equal(edit(d, '\\\\?\\' + path.join(d, 'game', 'x.bin')).denied, true);
    assert.equal(edit(d, '\\\\?\\' + path.join(d, 'crates', 'emax-gpu', 'lib.rs')).denied, false);
    const unc = `\\\\localhost\\${d[0].toLowerCase()}$${d.slice(2)}\\game\\x.bin`;
    assert.ok(blocked(run(d, { input: { tool_input: { file_path: unc } } })));
    assert.ok(blocked(run(d, { input: { tool_input: { file_path: path.join(d, 'game.', 'x.bin') } } })));
    assert.ok(blocked(run(d, { input: { tool_input: { file_path: path.join(d, 'game ', 'x.bin') } } })));
  });

  test('windows: a UNC EMAX_GAME_DIR does not block local edits', () => {
    const d = project();
    assert.equal(edit(d, path.join(d, 'crates', 'emax-gpu', 'lib.rs'), { EMAX_GAME_DIR: '\\\\nas\\games\\title' }).code, 0);
  });

  test('windows: EMAX_GAME_DIR with a trailing dot or the \\\\?\\ prefix still protects', () => {
    const d = project();
    const game = fs.mkdtempSync(path.join(os.tmpdir(), 'edit-scope-game-'));
    assert.equal(edit(d, path.join(game, 'x.bin'), { EMAX_GAME_DIR: game + '.' }).denied, true);
    assert.equal(edit(d, path.join(game, 'x.bin'), { EMAX_GAME_DIR: '\\\\?\\' + game }).denied, true);
  });

  test('windows: case-insensitive and Git Bash /c/ paths', () => {
    const d = project();
    run(d, { args: ['set', 'crates/emax-shader'] });
    assert.equal(edit(d, path.join(d, 'CRATES', 'Emax-Shader', 'a.rs')).denied, false);
    const msys = '/' + d[0].toLowerCase() + d.slice(2).replace(/\\/g, '/') + '/crates/emax-gpu/lib.rs';
    assert.equal(edit(d, msys).denied, true);
  });
}
