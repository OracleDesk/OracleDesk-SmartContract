# Agent manifest

OracleDesk agent manifests identify the decision engine that produced a reasoning
trace. A manifest commits to the strategy name/version/source commit, optional
model identity, prompt-template digest, decision-affecting configuration digest,
Node version and lockfile digest. It does not publish prompt contents, model
weights, credentials, RPC endpoints or local paths.

The v1 object uses the `oracledesk.agent-manifest.v1` schema. Its hash is:

```text
SHA-256("oracledesk.manifest.v1" || canonicalize(manifest))
```

Configuration is intentionally allow-listed in `agents/core/manifest.ts`.
Only `strategy`, `tunables`, `risk`, `sizing`, `fairValue`, `inventory`
and `execution` are eligible. Secret-like nested keys are removed before
canonicalization. Add a configuration section to the allow-list only when it
can change a decision.

This module defines the reproducible format and local hash. Registry commitment,
per-trace version binding and startup enforcement are the on-chain/runtime
integration steps tracked separately in issue #347; a local manifest hash alone
must not be treated as proof that a registry has committed it.
