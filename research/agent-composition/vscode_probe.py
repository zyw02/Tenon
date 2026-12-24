"""Prepare offline VS Code fixture extensions under a disposable lab directory."""
import json
from pathlib import Path
import sys

root = Path(sys.argv[1]).resolve()
root.mkdir(parents=True)
ext = root / "extensions"
ext.mkdir()
count = int(sys.argv[2])
assigned = int(sys.argv[3])
if not 0 <= assigned < count:
    raise ValueError("Require at least one ungrouped extension")


def package(directory, name, commands=()):
    directory.mkdir()
    data = {"name":name, "version":"1.0.0", "engines":{"vscode":"^1.96.0"},
            "publisher":"aioslab", "main":"./index.js", "extensionKind":["workspace"]}
    if not commands:
        data["activationEvents"] = ["onStartupFinished"]
    if commands:
        data["activationEvents"] = ["onCommand:" + cmd for cmd in commands]
        data["contributes"] = {"commands":[{"title":cmd,"command":cmd} for cmd in commands]}
    (directory/"package.json").write_text(json.dumps(data))


ids = []
for i in range(count):
    name = f"example-{i:03}"
    cmd = f"aioslab.{name}.identify"
    ids.append([f"aioslab.{name}",cmd])
    folder = ext / f"aioslab.{name}-1.0.0"
    package(folder,name,[cmd])
    (folder/"index.js").write_text("""
const vscode = require('vscode');
exports.activate = context => {
    require('fs').writeFileSync(require('path').resolve(__dirname,'../../started',context.extension.id), String(process.pid));
    const command = context.extension.packageJSON.contributes.commands[0].command;
    context.subscriptions.push(vscode.commands.registerCommand(command, () =>
        ({id:context.extension.id, pid:process.pid})));
};
""")

probe = ext / "aioslab.driver-1.0.0"
package(probe, "driver")
(probe/"ids.json").write_text(json.dumps(ids))
(probe/"index.js").write_text("""
const vscode = require('vscode');
const fs = require('fs');
const path = require('path');
const assert = require('assert').strict;
const ids = require('./ids.json');

// Each host reports only its own active extensions. Count shared markers instead.
const active = () => fs.readdirSync(path.resolve(__dirname,'../../started')).length;
exports.activate = async () => {
    const result = {version:vscode.version, driver:process.pid, localVisible:ids.filter(
        ([id])=>vscode.extensions.getExtension(id)!==undefined).length, initial:active(), replies:[]};
    try {
        assert.equal(result.initial, 0);
        for (const [id,command] of ids) {
            const reply = await vscode.commands.executeCommand(command);
            assert.equal(reply.id,id);
            result.replies.push(reply);
            if(result.replies.length === 1) result.afterFirst = active();
        }
        result.found = new Set(result.replies.map(r=>r.id)).size;
        result.activated = active();
        result.hosts = [...new Set(result.replies.map(r=>r.pid))];
        assert.equal(result.afterFirst, 1);
        assert.equal(result.activated, ids.length);
        assert.equal(result.hosts.length, EXPECTED_HOSTS);
    } finally {
        fs.writeFileSync(path.resolve(__dirname,'..','..','result.json'),JSON.stringify(result));
        await vscode.commands.executeCommand('workbench.action.quit');
    }
};
""".replace("EXPECTED_HOSTS", str(1 + int(bool(assigned)))))
settings = root/"user/User"
settings.mkdir(parents=True)
prefs = {
    "security.workspace.trust.enabled":False,"telemetry.telemetryLevel":"off",
    "update.mode":"none","extensions.autoUpdate":False,"extensions.autoCheckUpdates":False,
    "workbench.startupEditor":"none","chat.disableAIFeatures":True
}
# Run a regular window. Development mode ignores extension affinity.
if assigned:
    prefs["extensions.experimental.affinity"] = {name:1 for name, _ in ids[:assigned]}
(settings/"settings.json").write_text(json.dumps(prefs))
(root/"workspace").mkdir()
(root/"started").mkdir()
