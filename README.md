# cpu-claim

Run one process tree on the priority CPUs.

MCP tools:

- `cpu.status`: inspect the live scope
- `cpu.wait`: block until the lanes are free or a timeout elapses

`cpu-claim run --purpose TEXT -- COMMAND...` waits, then starts the fixed
`cpu-priority-claim.scope`. Its cgroup is the claim; inherited scheduler
affinity enforces the configured CPU set. The claim ends when its last process
exits.

`cpu-lanes COMMAND...` runs bulk work at low scheduler priority. At launch, it
excludes priority CPUs only while the claim scope exists.

```bash
./check.py verify
cargo run -p cpu-claim -- mcp serve
cargo run -p cpu-claim -- run --purpose measurement -- COMMAND...
./scripts/install-local.sh
```

`.mcp-depot.toml` is optional; the binary runs directly.
