"""Checks on mapping rows and fully qualified column dependency graphs."""


def validate(rows, *, key, required=(), checks=None):
    """Validate a nonempty result in one pass, retaining only composite keys."""
    key = tuple(key)
    required = tuple(required)
    if not key:
        raise ValueError("missing key definition")
    seen = set()
    for i, row in enumerate(rows, 1):
        for field in (*key, *required):
            if row.get(field) is None:
                raise ValueError(f"row {i}: missing {field}")
        identity = tuple(row[k] for k in key)
        if identity in seen:
            raise ValueError(f"row {i}: duplicate key")
        seen.add(identity)
        for name, predicate in (checks or {}).items():
            if not predicate(row):
                raise ValueError(f"row {i}: failed {name}")
    if not seen:
        raise ValueError("empty result")
    return len(seen)


def origins(column, dependencies, sources):
    """Expand a DAG to declared source columns. Reject incomplete traces."""
    memo = {}
    visiting = set()
    sources = set(sources)

    def visit(name):
        if name in visiting:
            raise ValueError(f"cycle at {name}")
        if name in memo:
            return memo[name]
        if name in sources:
            if name in dependencies:
                raise ValueError(f"ambiguous source {name}")
            return frozenset([name])
        parents = dependencies.get(name)
        if not isinstance(parents, (list, tuple, set, frozenset)) or not parents:
            raise ValueError(f"unknown column {name}")
        visiting.add(name)
        memo[name] = frozenset().union(*(visit(parent) for parent in parents))
        visiting.remove(name)
        return memo[name]

    return visit(column)
