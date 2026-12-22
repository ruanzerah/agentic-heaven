import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { makeTempDir } from "./helpers.js";
import { resolveConfinedPath } from "../bolt/paths.js";

test("bolt/paths.js confines reads and writes to the real checkout", t => {
  const tmp = makeTempDir("bolt-paths-");
  t.after(() => fs.rmSync(tmp, { recursive: true, force: true }));
  const root = path.join(tmp, "checkout");
  fs.mkdirSync(root);
  const inside = path.join(root, "inside.txt");
  const outside = path.join(tmp, "outside.txt");
  fs.writeFileSync(inside, "ok");
  fs.writeFileSync(outside, "secret");
  fs.symlinkSync(outside, path.join(root, "escape-link"));
  fs.symlinkSync(inside, path.join(root, "inside-link"));
  fs.symlinkSync(tmp, path.join(root, "escape-dir"));
  fs.symlinkSync(path.join(tmp, "missing.txt"), path.join(root, "dangling"));

  assert.equal(resolveConfinedPath(root, "inside.txt"), inside);
  assert.equal(resolveConfinedPath(root, inside), inside);
  assert.equal(resolveConfinedPath(root, "inside-link"), inside);
  assert.equal(resolveConfinedPath(root, "nested/new.txt"),
    path.join(root, "nested/new.txt"));
  assert.equal(resolveConfinedPath(root, "../outside.txt"), null);
  assert.equal(resolveConfinedPath(root, outside), null);
  assert.equal(resolveConfinedPath(root, "escape-link"), null);
  assert.equal(resolveConfinedPath(root, "escape-dir/outside.txt"), null);
  assert.equal(resolveConfinedPath(root, "dangling"), null);
  assert.equal(resolveConfinedPath(root, "~/.ssh/id_rsa"), null);
  assert.equal(resolveConfinedPath(root, "bad\0name"), null);
  assert.equal(resolveConfinedPath(root, ""), null);
  assert.equal(resolveConfinedPath(root, 7), null);
});
