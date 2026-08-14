# cpu-claim

Advisory exclusive claim over externally configured priority CPU lanes.

MCP tools:

- `cpu.claim`: hold the lanes for this MCP process
- `cpu.status`: inspect the live claimant
- `cpu.release`: release this process's claim

The claim is an exclusive kernel lock beneath `$XDG_RUNTIME_DIR/cpu-claim`.
Process death releases it. The remaining file is inert metadata.

`cpu-lanes COMMAND...` runs bulk work at low scheduler priority. At launch, it
excludes priority CPUs only when the same kernel lock is held.

```bash
./check.py verify
cargo run -p cpu-claim -- mcp serve
./scripts/install-local.sh
```

`.mcp-depot.toml` is optional; the binary runs directly.
