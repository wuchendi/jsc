// The evaluation of a module graph with a top-level `await`: the
// `Evaluate`, `InnerModuleEvaluation` and `AsyncModuleExecution*`
// operations of ECMA-262 §16.2.1.6. It is compiled into the program, after
// the user's code, so it touches no builtin that code can change.

// [[Status]]
const LINKED = 0;
const EVALUATING = 1;
const EVALUATING_ASYNC = 2;
const EVALUATED = 3;

// [[AsyncEvaluationOrder]]; else a positive integer.
const UNSET = 0;
const DONE = -1;

function record(body, awaits) {
  return {
    body,
    awaits,
    requests: list(),
    status: LINKED,
    index: 0,
    ancestor: 0,
    root: null,
    order: UNSET,
    pending: 0,
    parents: list(),
    failed: false,
    error: undefined,
    below: null,
  };
}

function list() {
  return { first: null, last: null };
}

function append(to, module) {
  const entry = { module, next: null };
  if (to.last === null) to.first = entry;
  else to.last.next = entry;
  to.last = entry;
}

let visited = 0;
let ordered = 0;
// The modules being evaluated, linked by `below`.
let stack = null;

function inner(module) {
  if (module.status !== LINKED) {
    if (module.failed) throw module.error;
    return;
  }
  module.status = EVALUATING;
  module.index = module.ancestor = visited++;
  module.below = stack;
  stack = module;
  for (let at = module.requests.first; at !== null; at = at.next) {
    let required = at.module;
    inner(required);
    if (required.status === EVALUATING) {
      if (required.ancestor < module.ancestor) module.ancestor = required.ancestor;
    } else {
      required = required.root;
      if (required.failed) throw required.error;
    }
    if (required.order > 0) {
      module.pending++;
      append(required.parents, module);
    }
  }
  if (module.pending > 0 || module.awaits) {
    module.order = ++ordered;
    if (module.pending === 0) execute(module);
  } else {
    module.body();
  }
  if (module.ancestor !== module.index) return;
  let member;
  do {
    member = stack;
    stack = member.below;
    member.status = member.order === UNSET ? EVALUATED : EVALUATING_ASYNC;
    member.root = module;
  } while (member !== module);
}

async function execute(module) {
  try {
    await module.body();
  } catch (error) {
    rejected(module, error);
    return;
  }
  fulfilled(module);
}

function complete(module) {
  module.order = DONE;
  module.status = EVALUATED;
  if (module === entry) settle();
}

function fulfilled(module) {
  if (module.status === EVALUATED) return;
  complete(module);
  const ready = list();
  gather(module, ready);
  for (let at = ready.first; at !== null; at = at.next) {
    const parent = at.module;
    if (parent.status === EVALUATED) continue;
    if (parent.awaits) {
      execute(parent);
      continue;
    }
    try {
      parent.body();
    } catch (error) {
      rejected(parent, error);
      continue;
    }
    complete(parent);
  }
}

// Add the ancestors of `module` that wait for nothing else to `ready`, in
// their evaluation order.
function gather(module, ready) {
  for (let at = module.parents.first; at !== null; at = at.next) {
    const parent = at.module;
    if (parent.root.failed || --parent.pending > 0) continue;
    insert(ready, parent);
    if (!parent.awaits) gather(parent, ready);
  }
}

function insert(ready, module) {
  let before = null;
  let at = ready.first;
  while (at !== null && at.module.order < module.order) {
    before = at;
    at = at.next;
  }
  const entry = { module, next: at };
  if (before === null) ready.first = entry;
  else before.next = entry;
}

function rejected(module, error) {
  if (module.status === EVALUATED) return;
  fail(module, error);
  module.order = DONE;
  for (let at = module.parents.first; at !== null; at = at.next) rejected(at.module, error);
  if (module === entry) settle();
}

function fail(module, error) {
  module.failed = true;
  module.error = error;
  module.status = EVALUATED;
}

// Resolves the promise of `evaluate` once `entry` has settled.
let settle = () => {};

// The promise of the evaluation of `entry`.
async function evaluate() {
  try {
    inner(entry);
  } catch (error) {
    for (; stack !== null; stack = stack.below) {
      fail(stack, error);
      stack.root = stack;
    }
    throw error;
  }
  if (entry.status !== EVALUATED) {
    await {
      then(resolve) {
        if (entry.status === EVALUATED) resolve();
        else settle = resolve;
      },
    };
  }
  if (entry.failed) throw entry.error;
}
