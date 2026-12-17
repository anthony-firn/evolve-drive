# evolve-drive-mcp

A local program that lets an AI assistant (Claude Code, Codex, Claude Desktop and other MCP clients) read and
write your Evolve Drive. It becomes one of your paired devices: your files stay end-to-end encrypted, and the node
never sees them or the device's name.

1. Put `evolve-drive-mcp` somewhere on your PATH (or note where it is).
2. Pair it: `evolve-drive-mcp pair https://your-node.example`, then approve the code it prints with "Add a device"
   in the Evolve Drive web app.
3. Add it to your AI client: `evolve-drive-mcp --read-only` is the safe way to start.
4. See it, and revoke it any time, in the web app under Devices ("AI assistant (computer name)").

Full guide: https://github.com/anthony-firn/evolve-drive/blob/main/docs/mcp.md
Licence: Apache-2.0 (LICENSE, NOTICE).
