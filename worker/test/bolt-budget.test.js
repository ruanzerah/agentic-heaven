import assert from "node:assert/strict";
import test from "node:test";
import { parseCodemodeSource } from "@earendil-works/pi-codemode";
import { CODEMODE_TIMEOUT_MS, confineCodemodeCode } from "../bolt/budget.js";

test("Bolt Code Mode enforces a 60 s timeout and preserves the output limit", () => {
  const plain = confineCodemodeCode("return 1");
  assert.equal(plain, `// @options: {"timeout_ms":60000}\nreturn 1`);
  const parsedPlain = parseCodemodeSource(plain);
  assert.deepEqual(parsedPlain.options, { timeoutMs: CODEMODE_TIMEOUT_MS });
  assert.equal(parsedPlain.code, "\nreturn 1");

  const longer = confineCodemodeCode('// @options: {"timeout_ms": 999999, "max_output_tokens": 500}\nreturn 2');
  assert.equal(longer, `// @options: {"timeout_ms":60000,"max_output_tokens":500}\nreturn 2`);
  const parsedLonger = parseCodemodeSource(longer);
  assert.deepEqual(parsedLonger.options, { timeoutMs: CODEMODE_TIMEOUT_MS, maxOutputTokens: 500 });
  assert.equal(parsedLonger.code, "\nreturn 2");

  const malformed = confineCodemodeCode("// @options: {oops\nreturn 3");
  assert.equal(malformed, `// @options: {"timeout_ms":60000}\nreturn 3`);
  assert.deepEqual(parseCodemodeSource(malformed).options, { timeoutMs: CODEMODE_TIMEOUT_MS });

  const invalidTokens = confineCodemodeCode('// @options: {"max_output_tokens": -1}\nreturn 4');
  assert.equal(invalidTokens, `// @options: {"timeout_ms":60000}\nreturn 4`);

  const crlf = confineCodemodeCode('// @options: {"max_output_tokens": 7}\r\nreturn 5');
  assert.deepEqual(parseCodemodeSource(crlf).options,
    { timeoutMs: CODEMODE_TIMEOUT_MS, maxOutputTokens: 7 });
});
