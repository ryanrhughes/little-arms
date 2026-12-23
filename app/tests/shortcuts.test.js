const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');
const {qml, method} = require('./clipboard-qml');

const main = qml('Main');
const actions = fs.readFileSync(require.resolve('../qml/Actions.js'), 'utf8');
const Actions = {Schema: {rows: []}};
vm.runInNewContext(actions.replace(/^\.(pragma|import).*$/gm, ''), Actions);
const shortcutOverrides = {};
const context = {Actions, Desktop: {quick: false}, shortcutOverrides, claimedChords: {}};
vm.runInNewContext(method(main, 'sequencesFor'), context);
const defaults = new Map(Array.from(main.matchAll(/root\.sequencesFor\("([^"]+)", (\[.*?\])\)/g),
  ([, name, keys]) => [name, JSON.parse(keys)]));

// Qt's XKB mapper offers both spellings for a single physical press.
for (const [name, chord, symbol] of [
  ['session.next', 'Alt+Shift+]', 'Alt+}'],
  ['session.previous', 'Alt+Shift+[', 'Alt+{'],
  ['client.tab.next', 'Ctrl+Shift+]', 'Ctrl+}'],
  ['client.tab.previous', 'Ctrl+Shift+[', 'Ctrl+{'],
  ['client.sidebar.toggle', 'Ctrl+Shift+/', 'Ctrl+?'],
]) {
  const keys = context.sequencesFor(name, defaults.get(name));
  assert.deepEqual([...keys].filter(k => k === chord || k === symbol), [chord], name);
  assert.equal(Actions.chordKey(chord), Actions.chordKey(symbol));
}

for (const key of `[]/\\;',.\`-=1234567890`) {
  const chord = `Alt+Shift+${key}`;
  shortcutOverrides['session.next'] = chord;
  assert.deepEqual([...context.sequencesFor('session.next', defaults.get('session.next'))], [chord]);
}
assert.deepEqual([...Actions.expandShortcut('Ctrl+=')], ['Ctrl+=', 'Ctrl++']);
assert.deepEqual([...Actions.expandShortcut('Ctrl+Shift+Tab')], ['Ctrl+Shift+Tab', 'Ctrl+Shift+Backtab']);
