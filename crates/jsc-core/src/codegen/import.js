// `import()` (`EvaluateImportCall` and `ContinueDynamicImport` of ECMA-262
// §13.3.10), added to evaluator.js in a program that contains one. The code
// that calls `load` may run before this program's own, whose bindings are
// therefore only used after the first `await`.

// `import(specifier, options)` in the program `referrer`.
async function load(referrer, specifier, options) {
  const name = `${specifier}`
  if (options !== undefined) check(options)
  await undefined
  const module = find(referrer, name)
  await evaluate(module)
  return module.namespace
}

function isObject(value) {
  return (
    value !== null && (typeof value === 'object' || typeof value === 'function')
  )
}

// No import attribute is supported.
function check(options) {
  if (!isObject(options)) {
    throw new TypeError('The second argument of import() must be an object')
  }
  const attributes = options.with
  if (attributes === undefined) return
  if (!isObject(attributes)) {
    throw new TypeError("The 'with' option of import() must be an object")
  }
  const entries = Object.entries(attributes)
  for (let i = 0; i < entries.length; i++) {
    if (typeof entries[i][1] !== 'string') {
      throw new TypeError('An import attribute value must be a string')
    }
  }
  if (entries.length > 0) {
    throw new SyntaxError(
      `Import attribute '${entries[0][0]}' is not supported`,
    )
  }
}
