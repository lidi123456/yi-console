import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import { extractContainerBefore, extractTokenFromLine } from '../src/codeNavToken.ts';
import { resolveCodeNavJump } from '../src/codeNavTarget.ts';
import { outline } from '../src/outline.ts';

describe('codeNavToken extraction', () => {
  test('extracts Lua colon method container without affecting TS/Rust type annotations', () => {
    const luaLine = '    return Player:heal(amount)';
    const luaTok = extractTokenFromLine(luaLine, 5, 0, luaLine.indexOf('heal') + 1, 'main.lua', []);
    assert.deepEqual(luaTok, {
      kind: 'symbol',
      text: 'heal',
      from: luaLine.indexOf('heal'),
      to: luaLine.indexOf('heal') + 4,
      line: 5,
      col: luaLine.indexOf('heal'),
      container: 'Player',
    });

    const selfLine = '    return self:applyDelta(bonus)';
    const selfTok = extractTokenFromLine(selfLine, 6, 0, selfLine.indexOf('applyDelta'), 'player.lua', []);
    assert.equal(selfTok?.container, 'self');
    assert.equal(selfTok?.text, 'applyDelta');

    // TypeScript `x: Type` must NOT treat `x` as a container for `Type`
    const tsLine = 'function run(player: Player) {}';
    const tsTok = extractTokenFromLine(tsLine, 1, 0, tsLine.indexOf('Player'), 'app.ts', []);
    assert.equal(tsTok?.kind, 'symbol');
    assert.equal(tsTok?.text, 'Player');
    assert.equal(tsTok?.container, undefined);
    assert.equal(extractContainerBefore(tsLine, tsLine.indexOf('Player'), 'app.ts'), undefined);

    // Lua `::label::` goto syntax must NOT treat single colon extraction over `::` as container
    const rsLine = 'let x = Foo::bar();';
    assert.equal(extractContainerBefore(rsLine, rsLine.indexOf('bar'), 'main.rs'), 'Foo');
  });

  test('recognizes Lua require/dofile, Zig @import, Dart package:, and Protobuf imports as paths', () => {
    const req1 = 'local Player = require("game.player.core")';
    const t1 = extractTokenFromLine(req1, 1, 0, req1.indexOf('player'), 'main.lua', ['String']);
    assert.equal(t1?.kind, 'path');
    assert.equal(t1?.text, 'game.player.core');

    const req2 = "local cfg = require 'common'";
    const t2 = extractTokenFromLine(req2, 2, 0, req2.indexOf('common') + 2, 'main.lua', ['String']);
    assert.equal(t2?.kind, 'path');
    assert.equal(t2?.text, 'common');

    const plainStr = 'local greeting = "hello"';
    const tPlain = extractTokenFromLine(plainStr, 3, 0, plainStr.indexOf('hello'), 'main.lua', ['String']);
    assert.equal(tPlain, null);

    const zigImp = 'const util = @import("util.zig");';
    const tZig = extractTokenFromLine(zigImp, 1, 0, zigImp.indexOf('util.zig'), 'main.zig', ['String']);
    assert.equal(tZig?.kind, 'path');
    assert.equal(tZig?.text, 'util.zig');

    const dartImp = "import 'package:demo/utils/math.dart' as m;";
    const tDart = extractTokenFromLine(dartImp, 1, 0, dartImp.indexOf('math.dart'), 'app.dart', ['String']);
    assert.equal(tDart?.kind, 'path');
    assert.equal(tDart?.text, 'package:demo/utils/math.dart');

    const protoImp = 'import "common.proto";';
    const tProto = extractTokenFromLine(protoImp, 2, 0, protoImp.indexOf('common.proto'), 'api.proto', ['String']);
    assert.equal(tProto?.kind, 'path');
    assert.equal(tProto?.text, 'common.proto');

    // Arbitrary custom-configured language extension inside an import statement works without frontend edits
    const solImp = 'import "ERC20.sol";';
    const tSol = extractTokenFromLine(solImp, 1, 0, solImp.indexOf('ERC20'), 'Token.sol', ['String']);
    assert.equal(tSol?.kind, 'path');
    assert.equal(tSol?.text, 'ERC20.sol');

    const luaComment = '-- see helper.lua:12';
    const tCmt = extractTokenFromLine(luaComment, 4, 0, luaComment.indexOf('helper.lua'), 'main.lua', ['LineComment']);
    assert.equal(tCmt?.kind, 'path');
    assert.equal(tCmt?.text, 'helper.lua:12');
  });

  test('filters Lua keywords unless accessed as member property', () => {
    const kwLine = 'local function run() end';
    assert.equal(extractTokenFromLine(kwLine, 1, 0, 1, 'main.lua', []), null);
    assert.equal(extractTokenFromLine(kwLine, 1, 0, kwLine.indexOf('end'), 'main.lua', []), null);

    // Common variable names like `message` and `service` must remain navigable
    const varLine = 'send(message, service)';
    assert.equal(extractTokenFromLine(varLine, 1, 0, varLine.indexOf('message'), 'app.ts', [])?.text, 'message');
    assert.equal(extractTokenFromLine(varLine, 1, 0, varLine.indexOf('service'), 'app.ts', [])?.text, 'service');
  });
});

describe('outline multi-language support', () => {
  test('extracts Lua outline and skips --[[ ]] block comments', () => {
    const src = [
      '--[[',
      'function fakeCommentFn() end',
      ']]',
      'local function helper(x)',
      '  return x',
      'end',
      'function Player:heal(amount)',
      '  return amount',
      'end',
      'Player.reset = function()',
      'end',
    ].join('\n');
    const syms = outline('player.lua', src);
    assert.deepEqual(
      syms.map((s) => [s.name, s.kind, s.line]),
      [
        ['helper', 'function', 4],
        ['Player:heal', 'method', 7],
        ['Player.reset', 'function', 10],
      ],
    );
  });

  test('extracts Swift, Dart, Zig, Proto, SQL, PowerShell, Scala, and C++ outlines', () => {
    assert.deepEqual(
      outline('Engine.swift', 'struct Engine {\n  func start() {}\n}\nextension Engine {\n  func stop() {}\n}\n').map((s) => s.name),
      ['Engine', 'start', 'Engine', 'stop'],
    );
    assert.deepEqual(
      outline('app.dart', 'class Repo {\n  void load() {}\n}\ntypedef Callback = void Function();\n').map((s) => s.name),
      ['Repo', 'load', 'Callback'],
    );
    assert.deepEqual(
      outline('util.zig', 'pub const Vec2 = struct {\n  pub fn zero() Vec2 { return .{}; }\n};\n').map((s) => s.name),
      ['Vec2', 'zero'],
    );
    assert.deepEqual(
      outline('api.proto', 'message Req {}\nservice Api {\n  rpc Call(Req) returns (Req);\n}\n').map((s) => [s.name, s.kind]),
      [
        ['Req', 'struct'],
        ['Api', 'interface'],
        ['Call', 'method'],
      ],
    );
    assert.deepEqual(
      outline('schema.sql', '-- CREATE TABLE ignored (id INT);\nCREATE TABLE public.users (id INT);\nCREATE OR REPLACE FUNCTION calc() RETURNS INT;\n').map((s) => [s.name, s.kind]),
      [
        ['users', 'struct'],
        ['calc', 'function'],
      ],
    );
    assert.deepEqual(
      outline('deploy.ps1', '<#\nfunction Ignored {}\n#>\nclass Deployer {}\nfunction Invoke-Build {}\n').map((s) => s.name),
      ['Deployer', 'Invoke-Build'],
    );
    assert.deepEqual(
      outline('Runner.scala', 'trait Runner {\n  def execute(x: Int): Int = x\n}\n').map((s) => s.name),
      ['Runner', 'execute'],
    );
    assert.deepEqual(
      outline('widget.hh', 'class Widget {\n};\nvoid Widget::resize(int w) {}\n').map((s) => s.name),
      ['Widget', 'Widget::resize'],
    );
  });
});

describe('resolveCodeNavJump (independent diff tabs)', () => {
  test('same-file jump from working diff tab stays in diff tab and preserves side (b, a, del-file, rename, Windows case)', () => {
    const originB = { path: 'diff:/repo/src/a.ts', line: 40, col: 8, diff: true, side: 'b' };
    assert.deepEqual(
      resolveCodeNavJump({
        origin: originB,
        originNavPath: '/repo/src/a.ts',
        targetAbsPath: '/repo/src/a.ts',
        line: 12,
        col: 4,
        len: 6,
        targetHasChange: true,
      }),
      {
        openPath: 'diff:/repo/src/a.ts',
        diff: true,
        at: { line: 12, col: 4, len: 6, side: 'b' },
        destPoint: { path: 'diff:/repo/src/a.ts', line: 12, col: 4, diff: true, side: 'b', rev: undefined },
      },
    );

    // Side 'a' (split left pane or unified deleted chunk) preserves side 'a'
    const originA = { path: 'diff:/repo/src/a.ts', line: 35, col: 2, diff: true, side: 'a', rev: 'HEAD' };
    assert.deepEqual(
      resolveCodeNavJump({
        origin: originA,
        originNavPath: '/repo/src/old_a.ts',
        targetAbsPath: '/repo/src/old_a.ts',
        line: 9,
        col: 1,
        len: 3,
        targetHasChange: false,
      }),
      {
        openPath: 'diff:/repo/src/a.ts',
        diff: true,
        at: { line: 9, col: 1, len: 3, side: 'a' },
        destPoint: { path: 'diff:/repo/src/a.ts', line: 9, col: 1, diff: true, side: 'a', rev: 'HEAD' },
      },
    );

    // Purely deleted file diff preserves 'del-file' side
    const originDel = { path: 'diff:/repo/src/gone.ts', line: 20, col: 0, diff: true, side: 'del-file' };
    const resDel = resolveCodeNavJump({
      origin: originDel,
      originNavPath: '/repo/src/gone.ts',
      targetAbsPath: '/repo/src/gone.ts',
      line: 5,
      col: 2,
      len: 4,
      targetHasChange: true,
      targetIsDeleted: true,
    });
    assert.equal(resDel.openPath, 'diff:/repo/src/gone.ts');
    assert.equal(resDel.diff, true);
    assert.equal(resDel.at.side, 'del-file');

    // Windows drive/casing differences still match same diff tab
    const originWin = { path: 'diff:D:\\Repo\\Src\\App.ts', line: 50, col: 4, diff: true, side: 'b' };
    const resWin = resolveCodeNavJump({
      origin: originWin,
      originNavPath: 'D:\\Repo\\Src\\App.ts',
      targetAbsPath: 'd:/repo/src/app.ts',
      line: 10,
      col: 2,
      len: 5,
      targetHasChange: true,
    });
    assert.equal(resWin.openPath, 'diff:D:\\Repo\\Src\\App.ts');
    assert.equal(resWin.diff, true);
    assert.equal(resWin.at.side, 'b');
  });

  test('cross-file jump from diff tab opens diff tab when target also has changes, or normal tab when unchanged', () => {
    const origin = { path: 'diff:/repo/src/a.ts', line: 40, col: 8, diff: true, side: 'b' };

    const toChanged = resolveCodeNavJump({
      origin,
      originNavPath: '/repo/src/a.ts',
      targetAbsPath: '/repo/src/b.ts',
      line: 25,
      col: 10,
      len: 7,
      targetHasChange: true,
    });
    assert.deepEqual(toChanged, {
      openPath: 'diff:/repo/src/b.ts',
      diff: true,
      at: { line: 25, col: 10, len: 7, side: 'b' },
      destPoint: { path: 'diff:/repo/src/b.ts', line: 25, col: 10, diff: true, side: 'b' },
    });

    const toDeleted = resolveCodeNavJump({
      origin,
      originNavPath: '/repo/src/a.ts',
      targetAbsPath: '/repo/src/removed.ts',
      line: 3,
      col: 0,
      len: 4,
      targetHasChange: true,
      targetIsDeleted: true,
    });
    assert.equal(toDeleted.openPath, 'diff:/repo/src/removed.ts');
    assert.equal(toDeleted.diff, true);
    assert.equal(toDeleted.at.side, 'del-file');

    const toUnchanged = resolveCodeNavJump({
      origin,
      originNavPath: '/repo/src/a.ts',
      targetAbsPath: '/repo/src/c.ts',
      line: 88,
      col: 6,
      len: 5,
      targetHasChange: false,
    });
    assert.deepEqual(toUnchanged, {
      openPath: '/repo/src/c.ts',
      diff: false,
      at: { line: 88, col: 6, len: 5 },
      destPoint: { path: '/repo/src/c.ts', line: 88, col: 6, diff: false, side: 'b' },
    });
  });

  test('commit diff tab stays inside commit tab on same-file jump and uses diff/normal tab on cross-file jump', () => {
    const commitOrigin = {
      path: 'git:abc1234:src/a.ts',
      line: 30,
      col: 5,
      diff: true,
      side: 'a',
      rev: 'abc1234^',
    };
    const sameCommit = resolveCodeNavJump({
      origin: commitOrigin,
      originNavPath: '/repo/src/a.ts',
      targetAbsPath: '/repo/src/a.ts',
      line: 14,
      col: 2,
      len: 6,
      targetHasChange: false,
    });
    assert.deepEqual(sameCommit, {
      openPath: 'git:abc1234:src/a.ts',
      diff: true,
      at: { line: 14, col: 2, len: 6, side: 'a' },
      destPoint: { path: 'git:abc1234:src/a.ts', line: 14, col: 2, diff: true, side: 'a', rev: 'abc1234^' },
    });

    const crossCommitChanged = resolveCodeNavJump({
      origin: commitOrigin,
      originNavPath: '/repo/src/a.ts',
      targetAbsPath: '/repo/src/b.ts',
      line: 7,
      col: 0,
      len: 4,
      targetHasChange: true,
    });
    assert.equal(crossCommitChanged.openPath, 'diff:/repo/src/b.ts');
    assert.equal(crossCommitChanged.diff, true);
  });

  test('compare diff preserves compare mode when jumping to either compared file', () => {
    const cmpOrigin = {
      path: '/repo/src/left.ts',
      line: 18,
      col: 3,
      diff: true,
      side: 'a',
      comparePath: '/repo/src/right.ts',
    };
    const jumpLeft = resolveCodeNavJump({
      origin: cmpOrigin,
      originNavPath: '/repo/src/left.ts',
      targetAbsPath: '/repo/src/left.ts',
      line: 4,
      col: 0,
      len: 5,
      targetHasChange: false,
    });
    assert.equal(jumpLeft.openPath, '/repo/src/left.ts');
    assert.equal(jumpLeft.comparePath, '/repo/src/right.ts');
    assert.equal(jumpLeft.at.side, 'a');

    const jumpRight = resolveCodeNavJump({
      origin: cmpOrigin,
      originNavPath: '/repo/src/left.ts',
      targetAbsPath: '/repo/src/right.ts',
      line: 22,
      col: 4,
      len: 5,
      targetHasChange: false,
    });
    assert.equal(jumpRight.openPath, '/repo/src/left.ts');
    assert.equal(jumpRight.comparePath, '/repo/src/right.ts');
    assert.equal(jumpRight.at.side, 'b');

    const jumpThird = resolveCodeNavJump({
      origin: cmpOrigin,
      originNavPath: '/repo/src/left.ts',
      targetAbsPath: '/repo/src/third.ts',
      line: 9,
      col: 0,
      len: 3,
      targetHasChange: true,
    });
    assert.equal(jumpThird.openPath, 'diff:/repo/src/third.ts');
    assert.equal(jumpThird.comparePath, undefined);

    // Compare initiated from a diff:<path> tab preserves the diff: prefix on both compared sides
    const diffCmpOrigin = {
      path: 'diff:/repo/src/left.ts',
      line: 12,
      col: 2,
      diff: true,
      side: 'a',
      comparePath: '/repo/src/right.ts',
    };
    const jumpDiffLeft = resolveCodeNavJump({
      origin: diffCmpOrigin,
      originNavPath: '/repo/src/left.ts',
      targetAbsPath: '/repo/src/left.ts',
      line: 3,
      col: 1,
      len: 4,
      targetHasChange: true,
    });
    assert.equal(jumpDiffLeft.openPath, 'diff:/repo/src/left.ts');
    assert.equal(jumpDiffLeft.comparePath, '/repo/src/right.ts');
    assert.equal(jumpDiffLeft.at.side, 'a');

    const jumpDiffRight = resolveCodeNavJump({
      origin: diffCmpOrigin,
      originNavPath: '/repo/src/left.ts',
      targetAbsPath: '/repo/src/right.ts',
      line: 19,
      col: 0,
      len: 4,
      targetHasChange: false,
    });
    assert.equal(jumpDiffRight.openPath, 'diff:/repo/src/left.ts');
    assert.equal(jumpDiffRight.comparePath, '/repo/src/right.ts');
    assert.equal(jumpDiffRight.at.side, 'b');
  });

  test('search-replace preview on a normal file tab does not unexpectedly open a git diff tab', () => {
    // compare.replace renders MergeDiff (origin.diff === true) on a normal path with comparePath === undefined
    const replaceOrigin = { path: '/repo/src/a.ts', line: 15, col: 4, diff: true, side: 'a' };
    const sameFile = resolveCodeNavJump({
      origin: replaceOrigin,
      originNavPath: '/repo/src/a.ts',
      targetAbsPath: '/repo/src/a.ts',
      line: 4,
      col: 2,
      len: 6,
      targetHasChange: true,
    });
    assert.deepEqual(sameFile, {
      openPath: '/repo/src/a.ts',
      diff: false,
      at: { line: 4, col: 2, len: 6 },
      destPoint: { path: '/repo/src/a.ts', line: 4, col: 2, diff: false, side: 'b' },
    });

    const otherChangedFile = resolveCodeNavJump({
      origin: replaceOrigin,
      originNavPath: '/repo/src/a.ts',
      targetAbsPath: '/repo/src/b.ts',
      line: 22,
      col: 0,
      len: 5,
      targetHasChange: true,
    });
    assert.deepEqual(otherChangedFile, {
      openPath: '/repo/src/b.ts',
      diff: false,
      at: { line: 22, col: 0, len: 5 },
      destPoint: { path: '/repo/src/b.ts', line: 22, col: 0, diff: false, side: 'b' },
    });
  });

  test('normal file tab never unexpectedly jumps into a diff tab even when target has git changes', () => {
    const normalOrigin = { path: '/repo/src/a.ts', line: 10, col: 4, diff: false };
    const res = resolveCodeNavJump({
      origin: normalOrigin,
      originNavPath: '/repo/src/a.ts',
      targetAbsPath: '/repo/src/b.ts',
      line: 33,
      col: 2,
      len: 8,
      targetHasChange: true,
    });
    assert.deepEqual(res, {
      openPath: '/repo/src/b.ts',
      diff: false,
      at: { line: 33, col: 2, len: 8 },
      destPoint: { path: '/repo/src/b.ts', line: 33, col: 2, diff: false, side: 'b' },
    });
  });
});
