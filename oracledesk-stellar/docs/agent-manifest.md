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
Only decision-affecting sections are included (including `trading`, `maker`,
`fee`, `inventory`, `arb`, `watcher`, `restore` and risk/sizing
configuration). Secret-like nested keys are removed before canonicalization.
Add a configuration section to the allow-list only when it can change a
decision; do not add credentials, endpoints or operational settings.

At live startup, `agentd` computes the manifest from the strategy identity,
package version, source commit, redacted decision configuration, Node version
and package lockfile. It reads `manifest_head(agent)` and refuses to start if
the head is absent or differs. Set `MANIFEST_AUTO_COMMIT=1` only for a
controlled rollout: the runtime uploads the canonical manifest through its
configured trace store, commits its digest, then reads the registry head back
before allowing task execution. `GIT_COMMIT` may be supplied by the release
pipeline; otherwise the runtime resolves `git rev-parse HEAD` from its source
checkout.

The registry records a manifest version for every trace. Schema v3 includes
`manifest: { version, hash }`; verifiers compare both values against
`trace_manifest(trace_id)`. A missing registry binding is a verification
failure for v3, not an implicit legacy success. v1 and v2 trace formats and
hashes remain unchanged.

Upgrade procedure: deploy the registry WASM containing the manifest methods,
regenerate/install its bindings, commit the new engine manifest, then restart
the agent. For an engine change, commit the new manifest before starting the
new process. In-flight decisions built against an older version are rejected
by the registry's expected-version precondition; do not retry them under the
new manifest without re-evaluating the decision.
