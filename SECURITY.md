# Security policy

## Supported versions

| Version | Supported |
|---|---|
| 1.x | ✅ |
| < 1.0 | ❌ (please upgrade to 1.x) |

## Reporting a vulnerability

Please **do not** open a public issue for a security problem (memory unsafety, a data race,
undefined behavior reachable from safe code, a soundness hole in an `unsafe` block).

Report it privately through GitHub:
[Security → Report a vulnerability](https://github.com/razedproduction/pragma.core/security/advisories/new).

Include the version or commit, the platform, and a minimal reproduction if you have one.
You should get a first answer within a week. A confirmed issue is fixed in a patch release
of every supported version and published as a GitHub security advisory.

`unsafe` code is limited to `pragma_sync` and `pragma_sys`; every block is listed with its
invariants in [docs/unsafe.md](docs/unsafe.md).
