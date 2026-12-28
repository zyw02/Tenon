// Build-time only: TypeScript reads package declarations without executing
// the plugin. The selected methods produce both the wire trait and its grant.
import { existsSync, mkdirSync, readFileSync, realpathSync, writeFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { dirname, isAbsolute, join, relative, resolve } from 'node:path'
import { pathToFileURL } from 'node:url'

const packageName = /^(?:@[a-z0-9_-][a-z0-9_.-]*\/)?[a-z0-9_-][a-z0-9_.-]*$/u
const wireName = /^[A-Za-z][A-Za-z0-9._-]{0,127}$/u
const rustKeywords = new Set((
  'as async await break const continue crate dyn else enum extern false fn for gen if impl in ' +
  'let loop match mod move mut pub ref return self Self static struct super trait true type ' +
  'unsafe use where while abstract become box do final macro override priv try typeof unsized virtual yield'
).split(' '))
const reserved = new Set([...Object.getOwnPropertyNames(Object.prototype), 'then', 'prototype'])
// The wire macro serializes multiple parameters as one Serde tuple.
const MAX_TUPLE = 16
const isWireName = name => typeof name === 'string' && wireName.test(name) && !reserved.has(name)
const option = inner => `::std::option::Option<${inner}>`
const derives = [
  '#[derive(Debug, Clone, PartialEq, ::plugin_sdk::serde::Serialize, ::plugin_sdk::serde::Deserialize)]',
  '#[serde(crate = "plugin_sdk::serde")]',
]

function literal(value) {
  return `"${Array.from(value, char => {
    const code = char.codePointAt(0)
    if (code >= 0xd800 && code <= 0xdfff) throw new Error('unpaired surrogate in wire string literal')
    if (char === '"' || char === '\\') return '\\' + char
    return code < 32 || (code >= 127 && code <= 159) || code === 0x2028 || code === 0x2029
      ? `\\u{${code.toString(16)}}` : char
  }).join('')}"`
}

function typeName(value, fallback) {
  const parts = value.match(/[A-Za-z0-9]+/gu) ?? []
  const name = parts.map(part => part[0].toUpperCase() + part.slice(1)).join('')
  return /^[A-Za-z]/u.test(name) && !rustKeywords.has(name) ? name : fallback
}

function rustName(name) {
  const snake = name.replace(/([a-z0-9])([A-Z])/gu, '$1_$2').replace(/[.-]/gu, '_').toLowerCase()
  return rustKeywords.has(snake) || snake === '_' ? `wire_${snake}` : snake
}

function validate(spec) {
  if (!spec || typeof spec.package !== 'string' || !packageName.test(spec.package)) {
    throw new Error('select an installed npm package by name')
  }
  if (!isWireName(spec.service) || !isWireName(spec.key)) {
    throw new Error('select a portable Cordis service and wire key')
  }
  if (typeof spec.version !== 'string' || !/^(0|[1-9][0-9]{0,4})\.(0|[1-9][0-9]{0,4})$/u.test(spec.version)
    || spec.version.split('.').some(part => Number(part) > 65535)) {
    throw new Error('wire version must be two canonical u16 components')
  }
  if (typeof spec.trait !== 'string' || !/^[A-Z][A-Za-z0-9]*$/u.test(spec.trait)
    || rustKeywords.has(spec.trait)) {
    throw new Error('select a Rust trait name in PascalCase')
  }
  if (!Array.isArray(spec.methods) || spec.methods.length === 0) {
    throw new Error('select explicit methods and wire arities')
  }
  const used = new Set()
  for (const method of spec.methods) {
    if (!isWireName(method?.name) || !Number.isInteger(method.arity)
      || method.arity < 0 || method.arity > MAX_TUPLE) {
      throw new Error('invalid method name or wire arity')
    }
    const name = rustName(method.name)
    if (used.has(name)) throw new Error(`duplicate Rust method name ${name}`)
    used.add(name)
  }
}

function owningPackage(declaration, name) {
  let directory = dirname(realpathSync(declaration))
  while (true) {
    const manifest = join(directory, 'package.json')
    if (existsSync(manifest) && JSON.parse(readFileSync(manifest, 'utf8')).name === name) {
      return directory
    }
    const parent = dirname(directory)
    if (parent === directory) throw new Error(`cannot find npm package ${name}`)
    directory = parent
  }
}

function relativeInside(root, path) {
  const location = relative(root, realpathSync(path))
  return location.length > 0 && !isAbsolute(location) && !location.split(/[\\/]/u).includes('..')
}

function loadDeclarations(project, name) {
  const require = createRequire(join(project, 'package.json'))
  const ts = require('typescript')
  const options = {
    target: ts.ScriptTarget.ESNext,
    module: ts.ModuleKind.NodeNext,
    moduleResolution: ts.ModuleResolutionKind.NodeNext,
    strict: true,
    skipLibCheck: true,
    noEmit: true,
    types: [],
  }
  const declared = (pkg, from) => {
    const result = ts.resolveModuleName(
      pkg, from, options, ts.sys, undefined, undefined, ts.ModuleKind.ESNext,
    ).resolvedModule
    const path = result?.resolvedFileName
    if (!path || !/\.d\.(ts|mts|cts)$/u.test(path)) {
      throw new Error(`${pkg} does not resolve to an installed TypeScript declaration`)
    }
    return path
  }
  const entry = declared(name, join(project, 'cordis-bindings.mts'))
  const cordis = declared('@deepseek-ai/cordis', entry)
  const program = ts.createProgram([entry, cordis], options)
  const errors = ts.getPreEmitDiagnostics(program)
    .filter(diagnostic => diagnostic.category === ts.DiagnosticCategory.Error)
  if (errors.length) {
    throw new Error(ts.formatDiagnostics(errors, {
      getCanonicalFileName: file => file,
      getCurrentDirectory: () => project,
      getNewLine: () => '\n',
    }))
  }
  const checker = program.getTypeChecker()
  const module = checker.getSymbolAtLocation(program.getSourceFile(cordis))
  const exported = module && checker.getExportsOfModule(module).find(symbol => symbol.name === 'Context')
  if (!exported) throw new Error('installed Cordis did not declare Context')
  const context = exported.flags & ts.SymbolFlags.Alias ? checker.getAliasedSymbol(exported) : exported
  const root = owningPackage(entry, name)
  const owned = declaration => relativeInside(root, declaration.getSourceFile().fileName)
  return { ts, checker, program, context, owned }
}

function wireTypes(ts, checker, prefix) {
  const records = new Map()
  const enums = new Map()
  const brands = new Map()
  const building = new Set()
  const names = new Set([prefix, prefix + 'Service', prefix + 'Client', prefix + 'Ext'])
  const items = []
  const presence = `__${rustName(prefix)}_presence`
  let needsPresent = false
  let needsRequired = false
  const { TypeFlags: flags } = ts

  function unsupported(type, at) {
    throw new Error(`${at}: unsupported wire type ${checker.typeToString(type)}`)
  }

  function claim(hint) {
    return uniqueName(names, prefix + hint)
  }

  function uniqueName(used, stem) {
    let name = stem
    for (let suffix = 2; used.has(name); suffix++) name = stem + suffix
    used.add(name)
    return name
  }

  function parts(type) {
    const members = type.isUnion() ? type.types : [type]
    return {
      nullable: members.some(member => member.flags & flags.Null),
      omissible: members.some(member => member.flags & (flags.Undefined | flags.Void)),
      values: members.filter(member => !(member.flags & (flags.Undefined | flags.Void | flags.Null))),
    }
  }

  function valuesType(type, values, at) {
    if (values.length > 0 && values.every(member => member.flags & flags.StringLiteral)) {
      return stringEnum(type, values.map(member => member.value), at)
    }
    if (values.length === 2 && values.every(member => member.flags & flags.BooleanLiteral)) {
      return 'bool'
    }
    if (values.length !== 1) unsupported(type, at)
    return rust(values[0], at)
  }

  function jsonType(type, values, nullable, at) {
    if (nullable && !values.length) return '()'
    const inner = valuesType(type, values, at)
    return nullable ? option(inner) : inner
  }

  function stringEnum(type, values, at) {
    const choices = values.slice().sort()
    const key = JSON.stringify([type.aliasSymbol?.name, choices])
    if (enums.has(key)) return enums.get(key)
    const name = claim(typeName(type.aliasSymbol?.name ?? at.split('.').at(-1), 'Choice'))
    const members = new Set()
    const variants = choices.map(value => [
      `    #[serde(rename = ${literal(value)})]`,
      `    ${uniqueName(members, typeName(value, 'Value'))},`,
    ].join('\n'))
    enums.set(key, name)
    items.push([...derives, `pub enum ${name} {`, ...variants, '}'].join('\n'))
    return name
  }

  function scalar(type) {
    if (type.flags & flags.String) return '::std::string::String'
    if (type.flags & flags.Number) return 'f64'
    if (type.flags & flags.Boolean) return 'bool'
  }

  function branded(type, at) {
    if (type.types.length !== 2) unsupported(type, at)
    const primitive = type.types.find(scalar)
    const branding = type.types.find(member => member !== primitive)
    if (!primitive || !(branding.flags & flags.Object) || branding.getCallSignatures().length
      || branding.getConstructSignatures().length || checker.getIndexInfosOfType(branding).length) {
      unsupported(type, at)
    }
    const fields = checker.getPropertiesOfType(branding)
    const marker = fields[0]?.valueDeclaration ?? fields[0]?.getDeclarations()?.[0]
    if (fields.length !== 1 || !marker || !ts.isPropertySignature(marker)
      || !(ts.getCombinedModifierFlags(marker) & ts.ModifierFlags.Readonly)
      || !ts.isComputedPropertyName(marker.name)
      || !(checker.getTypeAtLocation(marker.name.expression).flags & flags.UniqueESSymbol)) {
      unsupported(type, at)
    }
    const identity = checker.getTypeAtLocation(marker.name.expression)
    const label = checker.getTypeOfSymbolAtLocation(fields[0], marker)
    if (!(label.flags & flags.StringLiteral)) unsupported(type, at)
    const base = scalar(primitive)
    const key = JSON.stringify([identity.symbol?.name, identity.symbol?.declarations?.[0]?.getStart(),
      identity.symbol?.declarations?.[0]?.getSourceFile().fileName, label.value, base])
    if (brands.has(key)) return brands.get(key)
    const labelName = type.aliasTypeArguments?.length ? label.value : type.aliasSymbol?.name ?? label.value
    const name = claim(typeName(labelName, 'Brand'))
    brands.set(key, name)
    items.push([...derives, '#[serde(transparent)]', `pub struct ${name}(pub ${base});`].join('\n'))
    return name
  }

  function rust(type, at) {
    const primitive = scalar(type)
    if (primitive) return primitive
    if (type.isIntersection()) return branded(type, at)
    if (type.isUnion() || type.flags & flags.StringLiteral) {
      return valuesType(type, type.isUnion() ? type.types : [type], at)
    }
    if (checker.isArrayType(type)) {
      return `::std::vec::Vec<${argument(checker.getTypeArguments(type)[0], `${at} element`)}>`
    }
    if (checker.isTupleType(type) && type.target.elementFlags.every(flag => flag === ts.ElementFlags.Required)) {
      const entries = checker.getTypeArguments(type).map((element, i) => argument(element, `${at}[${i}]`))
      if (entries.length < 1 || entries.length > MAX_TUPLE) unsupported(type, at)
      return `(${entries.join(', ')},)`
    }
    if (!(type.flags & flags.Object) || type.getSymbol()?.flags & ts.SymbolFlags.Class
      || type.getCallSignatures().length || type.getConstructSignatures().length
      || checker.getIndexInfosOfType(type).length || checker.isTupleType(type)) {
      unsupported(type, at)
    }
    if (building.has(type)) throw new Error(`${at}: recursive wire type`)
    if (records.has(type)) return records.get(type)
    const properties = checker.getPropertiesOfType(type)
    if (!properties.length) unsupported(type, at)
    const name = claim(`Data${records.size + 1}`)
    records.set(type, name)
    building.add(type)
    const used = new Set()
    const rendered = []
    for (const field of properties) {
      const node = field.valueDeclaration ?? field.getDeclarations()?.[0]
      if (!node || !ts.isPropertySignature(node) || !/^[A-Za-z_][A-Za-z0-9_.-]*$/u.test(field.name)) {
        unsupported(type, at)
      }
      const fieldName = rustName(field.name)
      if (used.has(fieldName)) throw new Error(`${at}: duplicate Rust field name ${fieldName}`)
      used.add(fieldName)
      const fieldType = checker.getTypeOfSymbolAtLocation(field, node)
      const location = `${at}.${field.name}`
      const optional = Boolean(field.flags & ts.SymbolFlags.Optional)
      const { nullable, omissible, values } = parts(fieldType)
      if (omissible && !optional) unsupported(fieldType, location)
      let inner = jsonType(fieldType, values, nullable, location)
      if (field.name !== fieldName) rendered.push(`    #[serde(rename = ${literal(field.name)})]`)
      if (optional) {
        needsPresent = true
        rendered.push(`    #[serde(default, skip_serializing_if = "::std::option::Option::is_none", deserialize_with = "${presence}::present")]`)
        inner = option(inner)
      } else if (nullable && values.length) {
        needsRequired = true
        rendered.push(`    #[serde(deserialize_with = "${presence}::required")]`)
      }
      rendered.push(`    pub ${fieldName}: ${inner},`)
    }
    building.delete(type)
    items.push([...derives, `pub struct ${name} {`, ...rendered, '}'].join('\n'))
    return name
  }

  function argument(type, at, optional = false) {
    const { nullable, omissible, values } = parts(type)
    if (omissible && !optional) unsupported(type, at)
    return jsonType(type, values, nullable, at)
  }

  function result(type, at) {
    const { nullable, omissible, values } = parts(type)
    if (!values.length) return '()'
    const inner = valuesType(type, values, at)
    return nullable || omissible ? option(inner) : inner
  }

  function definitions() {
    const helper = (name, inner, result) => [
      `    pub(super) fn ${name}<'de, D, T>(value: D) -> ::std::result::Result<${inner}, D::Error>`,
      '    where D: ::plugin_sdk::serde::Deserializer<\'de>, T: ::plugin_sdk::serde::Deserialize<\'de> {',
      `        T::deserialize(value)${result}`,
      '    }',
    ].join('\n')
    const helpers = [
      ...(needsPresent ? [helper('present', option('T'), '.map(Some)')] : []),
      ...(needsRequired ? [helper('required', 'T', '')] : []),
    ]
    return helpers.length
      ? [`mod ${presence} {\n${helpers.join('\n')}\n}`, ...items]
      : items
  }
  return { argument, result, definitions }
}

function methodSignature(ts, checker, symbol, arity, at) {
  const declaration = symbol.valueDeclaration ?? symbol.getDeclarations()?.[0]
  const type = checker.getTypeOfSymbolAtLocation(symbol, declaration)
  const matching = type.getCallSignatures().filter(signature => {
    const params = signature.getParameters()
    if (signature.getDeclaration()?.parameters.some(param => param.dotDotDotToken)) return false
    return params.length >= arity && params.slice(arity).every(param =>
      param.valueDeclaration?.questionToken || param.valueDeclaration?.initializer)
  })
  if (matching.length !== 1) {
    throw new Error(`${at}: expected exactly one overload for arity ${arity}, found ${matching.length}`)
  }
  const [signature] = matching
  if (signature.typeParameters?.length) throw new Error(`${at}: generic methods are unsupported`)
  return signature
}

export function generateCordisBindings(nodeProject, spec) {
  validate(spec)
  const { ts, checker, program, context, owned } = loadDeclarations(resolve(nodeProject), spec.package)
  const service = checker.getDeclaredTypeOfSymbol(context).getProperty(spec.service)
  const declaration = service?.getDeclarations()?.find(owned)
  if (!declaration) throw new Error(`${spec.package} does not declare Cordis service ${spec.service}`)
  const shape = checker.getTypeOfSymbolAtLocation(service, declaration)
  const types = wireTypes(ts, checker, spec.trait)
  const methods = spec.methods.map(({ name, arity }) => {
    const at = `${spec.service}.${name}`
    const symbol = shape.getProperty(name)
    const own = symbol?.getDeclarations()?.some(node => owned(node) &&
      !(ts.getCombinedModifierFlags(node) & (ts.ModifierFlags.Private | ts.ModifierFlags.Protected)))
    if (!own) throw new Error(`${at}: no declared public package method`)
    const signature = methodSignature(ts, checker, symbol, arity, at)
    const returned = signature.getReturnType()
    const promise = returned.getSymbol()
    const asynchronous = promise?.name === 'Promise' &&
      promise.getDeclarations()?.some(node => program.isSourceFileDefaultLibrary(node.getSourceFile()))
    const args = signature.getParameters().slice(0, arity).map((param, index) => {
      const node = param.valueDeclaration ?? param.getDeclarations()?.[0]
      const optional = Boolean(node?.questionToken || node?.initializer)
      return `arg${index + 1}: ${types.argument(checker.getTypeOfSymbolAtLocation(param, node), `${at} argument ${index + 1}`, optional)}`
    })
    const value = asynchronous ? checker.getAwaitedType(returned) : returned
    if (!value) throw new Error(`${at}: unresolved Promise result`)
    const result = types.result(value, `${at} result`)
    return [
      `    #[method(name = ${literal(name)})]`,
      `    ${asynchronous ? 'async ' : ''}fn ${rustName(name)}(${['&self', ...args].join(', ')}) -> ::plugin_sdk::Result<${result}>;`,
    ].join('\n')
  })
  const rust = [
    '// Generated by the Cordis binding generator.',
    ...types.definitions(),
    `#[::plugin_sdk::service(key = ${literal(spec.key)}, version = ${literal(spec.version)}, accessor = ${literal(rustName(spec.key))}, wire)]`,
    `pub trait ${spec.trait} {`,
    ...methods,
    '}',
    '',
  ].join('\n')
  const grant = {
    key: spec.key,
    version: spec.version,
    ...(spec.key !== spec.service ? { local: spec.service } : {}),
    methods: spec.methods.map(method => method.name),
    arity: Object.fromEntries(spec.methods.map(method => [method.name, method.arity])),
  }
  return { rust, grant }
}

function main(args) {
  if (args.length !== 3) {
    throw new Error('usage: node generate-bindings.mjs NODE_PROJECT SPEC.json OUTPUT_DIR')
  }
  const [project, path, output] = args
  const { rust, grant } = generateCordisBindings(project, JSON.parse(readFileSync(path, 'utf8')))
  mkdirSync(output, { recursive: true })
  writeFileSync(join(output, 'bindings.rs'), rust)
  writeFileSync(join(output, 'grant.json'), `${JSON.stringify(grant, null, 2)}\n`)
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  try {
    main(process.argv.slice(2))
  } catch (error) {
    console.error(error.message)
    process.exitCode = 1
  }
}
