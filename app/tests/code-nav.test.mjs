import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import { extractContainerBefore, extractTokenFromLine } from '../src/codeNavToken.ts';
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
