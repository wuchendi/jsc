// `import()` (`EvaluateImportCall` and `ContinueDynamicImport` of ECMA-262
// §13.3.10), added to evaluator.js in a program that contains one. The code
// that calls `load` may run before this program's own, whose bindings are
// therefore only used after the first `await`.

// `import(specifier, options)` in the program `referrer`.
async function load(referrer, specifier, options) {
  const name = `${specifier}`
  const json = options !== undefined && hasJsonType(options)
  await undefined
  const module = find(referrer, name, json)
  await evaluate(module)
  return module.namespace
}

function isObject(value) {
  return (
    value !== null && (typeof value === 'object' || typeof value === 'function')
  )
}

// `module`, which is a JSON module when `isJson`, if it is imported as one
// exactly then.
function typed(module, isJson, name, json) {
  if (isJson === json) return module
  throw new SyntaxError(
    isJson
      ? `'${name}' is a JSON module; import it with { type: "json" }`
      : `'${name}' is not a JSON module`,
  )
}

// Whether `options` holds the attribute `type: "json"`, the only one
// supported.
function hasJsonType(options) {
  if (!isObject(options)) {
    throw new TypeError('The second argument of import() must be an object')
  }
  const attributes = options.with
  if (attributes === undefined) return false
  if (!isObject(attributes)) {
    throw new TypeError("The 'with' option of import() must be an object")
  }
  const entries = Object.entries(attributes)
  for (let i = 0; i < entries.length; i++) {
    if (typeof entries[i][1] !== 'string') {
      throw new TypeError('An import attribute value must be a string')
    }
  }
  for (let i = 0; i < entries.length; i++) {
    const key = entries[i][0]
    const value = entries[i][1]
    if (key !== 'type' || value !== 'json') {
      throw new SyntaxError(
        `Import attribute '${key}: "${value}"' is not supported`,
      )
    }
  }
  return entries.length > 0
}
