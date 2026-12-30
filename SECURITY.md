# Security

## Reporting a vulnerability

Report it privately: open this repository's Security tab and choose "Report a
vulnerability". Please don't open a public issue. Include the version
(`agentdocker --version`), your operating system, and the steps that show the
problem.

AgentDocker is free software maintained on a best-effort basis. There is no
guaranteed response time and no bounty. A confirmed vulnerability is fixed in a
new release, and the reporter is credited unless they ask not to be.

## Supported versions

Only the latest stable release is patched.

## Scope

The `agentdocker` program as the CLI, the daemon, the hooks it installs into
agent tools and its MCP server; the installer; the updater; the desktop app; the
remote connector.

## What AgentDocker trusts

Your own account on the machine. The control socket and the store are readable
only by that account, and any program running as that account can use them.
AgentDocker does not defend against a program that already runs as you.

The agent tools it is wired into. Report a flaw in one of them to its maker.

## What stays on your machine

AgentDocker has no account, no server of its own and no usage reporting. Its
store (messages, the journal, the board, memory, checkpoints) stays on your
disk, unencrypted, in its home directory. It connects out to check for and
download releases, and for the features you switch on yourself: webhooks, the
memory mirror, the screen judge and the remote connector. Where the GitHub CLI
is installed and signed in, AgentDocker also asks GitHub about pull requests, as
you: when you run `gate` or `brief`, and in the app every two minutes for each
agent's branch.
