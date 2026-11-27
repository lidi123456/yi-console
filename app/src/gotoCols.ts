/** Map 0-based Unicode scalar (char) offset + length on a single line to 0-based UTF-16 code-unit bounds for CodeMirror. */
export function charRangeToUtf16(lineText: string, charCol: number, charLen: number): { from: number; to: number } {
  const startChar = Math.max(0, charCol);
  const endChar = Math.max(startChar, startChar + Math.max(0, charLen));
  let from = -1;
  let to = -1;
  let ci = 0;
  let u16 = 0;
  while (u16 < lineText.length) {
    if (from < 0 && ci === startChar) from = u16;
    if (ci === endChar) {
      to = u16;
      break;
    }
    const cp = lineText.codePointAt(u16)!;
    u16 += cp > 0xffff ? 2 : 1;
    ci += 1;
  }
  if (from < 0) from = lineText.length;
  if (to < 0) to = lineText.length;
  return { from, to };
}
