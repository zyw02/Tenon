// S3 metadata reader. The host supplies the compiled validators, so no JSON
// schema runtime is loaded by a native DSH plugin or by the Rust kernel.
export function readPluginManifest(input, schemas) {
  const validate = schemas.get(input?.manifestVersion);
  if (!validate) throw new Error("unsupported: manifestVersion");
  if (!validate(input)) {
    throw new Error("invalid_configuration: " + (validate.errors?.[0]?.instancePath || "plugin.json"));
  }
  const plugin = structuredClone(input);
  if (plugin.manifestVersion === "0.1") {
    // Keep required flags on individual legacy (key, name) bindings. Two named
    // imports of the same key need not share activation requirements.
    const { provides, inject, ...metadata } = plugin;
    return {
      ...metadata,
      provide: [...new Set(provides.map(({key}) => key))],
      inject: [...new Set(inject.filter(i => i.required).map(({key}) => key))],
      contracts: { provide: provides, inject },
    };
  }
  const declared = Array.isArray(plugin.provide) ? plugin.provide :
    plugin.provide === undefined ? [] : [plugin.provide];
  const required = new Set(Array.isArray(plugin.inject) ? plugin.inject : Object.keys(plugin.inject ?? {}));
  for (const entry of plugin.contracts?.provide ?? []) {
    if (!declared.includes(entry.key)) throw new Error("invalid_configuration: contracts.provide");
  }
  for (const entry of plugin.contracts?.inject ?? []) {
    entry.required = required.has(entry.key);
    entry.multiple ??= false;
  }
  // Metadata describes requirements. It never grants method access on its own.
  return plugin;
}
