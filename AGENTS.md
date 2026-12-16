# Tako maintainer notes

- Experimental Tako APIs and Tako-owned protocol, serialization, and storage-schema versions stay at `0`. Start stable HTTP APIs at `v1`. For experimental contracts, update producers, consumers, fixtures, and docs together without compatibility shims or independent version counters. External standards and dependency versions keep their required values. See [PROTOCOL.md](PROTOCOL.md).
- Skills in `sdk/javascript/skills/` are user-facing. Edit them there and run `bun website/scripts/sync-agent-skills.ts` to regenerate `skills/`, `.agents/skills/`, and `website/public/.well-known/agent-skills/`. Keep maintainer guidance out of these skills.
- Maintain website documentation with [commands/sync-docs.md](commands/sync-docs.md). For skills, MCP, and agent discovery changes, follow [commands/sync-agents.md](commands/sync-agents.md). The CLI embeds skills and `website/docs/` at build time.
- Before changing CLI output, read [.agents/internal/cli-output.md](.agents/internal/cli-output.md).
- Name CLI command groups with singular nouns (`tako secret`, `tako network server`, `tako db migration`). `logs` and `completions` name what they produce, and `db` and `kv` name the primitive.
- Config-schema, build/deploy-flow, and protocol refactors require `mise run test:cli` and `mise run test:e2e` in addition to affected tests. Fixtures live in `e2e/cli/` and `e2e/fixtures/`.
