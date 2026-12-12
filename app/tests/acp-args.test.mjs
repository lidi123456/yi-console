import assert from 'node:assert/strict';
import { describe, test } from 'node:test';
import { formatArgsInput, parseArgsInput } from '../src/acpPresets.ts';

describe('ACP agent argument parsing and formatting', () => {
  test('preserves Windows file paths unquoted and inside double quotes', () => {
    assert.deepEqual(
      parseArgsInput('D:\\tools\\agent\\cli.js --acp'),
      ['D:\\tools\\agent\\cli.js', '--acp'],
    );
    assert.deepEqual(
      parseArgsInput('"C:\\Program Files\\Agent\\cli.js" --stdio'),
      ['C:\\Program Files\\Agent\\cli.js', '--stdio'],
    );
    assert.deepEqual(
      parseArgsInput('\\\\server\\share\\agent.exe --acp'),
      ['\\\\server\\share\\agent.exe', '--acp'],
    );
  });

  test('handles targeted escapes outside and inside quotes', () => {
    // Outside quotes: only whitespace, ", and ' are escaped by backslash
    assert.deepEqual(
      parseArgsInput('foo\\ bar a\\"b a\\\'c D:\\new\\test'),
      ['foo bar', 'a"b', "a'c", 'D:\\new\\test'],
    );
    // Inside double quotes: only \" and \\ are unescaped
    assert.deepEqual(
      parseArgsInput('"say \\"hi\\"\\\\" "C:\\temp\\new"'),
      ['say "hi"\\', 'C:\\temp\\new'],
    );
    // Inside single quotes: completely literal
    assert.deepEqual(
      parseArgsInput("'C:\\Program Files\\Agent\\' '\\\"'"),
      ['C:\\Program Files\\Agent\\', '\\"'],
    );
  });

  test('does not unnecessarily quote or double-escape ordinary Windows paths', () => {
    const args = ['D:\\tools\\agent\\cli.js', '--acp'];
    const formatted = formatArgsInput(args);
    assert.equal(formatted, 'D:\\tools\\agent\\cli.js --acp');
    assert.deepEqual(parseArgsInput(formatted), args);
  });

  test('quotes trailing-backslash arguments so subsequent tokens stay separate', () => {
    const args = ['C:\\dir\\', '--acp'];
    const formatted = formatArgsInput(args);
    assert.equal(formatted, '"C:\\dir\\\\" --acp');
    assert.deepEqual(parseArgsInput(formatted), args);
  });

  test('round-trips arbitrary tricky argument lists losslessly', () => {
    const cases = [
      [],
      ['--acp', '--stdio'],
      ['D:\\tools\\agent\\cli.js'],
      ['C:\\Program Files\\Agent\\cli.js', '--config', 'D:\\my configs\\acp.json'],
      ['C:\\dir\\', 'next'],
      ['C:\\Program Files\\Agent\\', 'next'],
      ['\\\\server\\share\\cli.js', '\\\\server\\My Share\\cli.js'],
      ['\\\\\\server\\My Share\\dir\\\\', 'tail'],
      ['', 'a', ''],
      ['say "hi"', "it's", 'a\\"b', 'a\\\\"b', 'a\\\\\\"b', 'a\\\\\\b'],
      ['foo\\ bar', 'trailing\\\\', 'single\\', '"quoted"', "'single'"],
      ['tab\there', 'line\nbreak', '  leading-and-trailing  '],
    ];

    for (const input of cases) {
      const formatted = formatArgsInput(input);
      assert.deepEqual(
        parseArgsInput(formatted),
        input,
        `round-trip failed for ${JSON.stringify(input)} -> ${formatted}`,
      );
    }
  });
});
