import assert from 'node:assert/strict';
import test from 'node:test';
import { isSyncToolCallback, toolRootValueSync } from '../../node/tool-root-sync.mjs';

test('tool root preserves synchronous registry methods and disposers', () => {
  class NativeRoot {}
  const root = new NativeRoot();
  assert.equal(toolRootValueSync(['dsh.tools.root', 'setRoot', 'args', 0], root), true);
  for (const method of ['register', 'include', 'get', 'getAll']) {
    assert.equal(toolRootValueSync(['args', 0, method], () => {}), true);
    assert.equal(toolRootValueSync(['dsh.tools.root', 'setRoot', 'args', 0, method], () => {}), true);
  }
  const disposer = () => {};
  disposer.then = () => {};
  assert.equal(toolRootValueSync([], disposer), true);
  assert.equal(toolRootValueSync([], {}), false);
});

test('tool definitions keep execute async and native presentation callbacks sync', () => {
  assert.equal(toolRootValueSync([0, 'execute'], () => {}), false);
  assert.equal(toolRootValueSync(['args', 0, 'execute'], () => {}), false);
  assert.equal(toolRootValueSync([0, 'output', 'render'], () => {}), true);
  assert.equal(toolRootValueSync([0, 'isConcurrencySafe'], () => {}), true);
  assert.equal(isSyncToolCallback([2, 'guidance', 'text']), true);
  assert.equal(isSyncToolCallback([2, 'execute']), false);
});
