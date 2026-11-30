#!/usr/bin/env bash
#MISE description="Validate every OpenSpec change and spec"
# This task runs the release binary of OpenSpec. It needs no node.
# mise refuses OpenSpec's GitHub attestations, because they name its package
# tag. So mise checks the release by its checksum alone.
#MISE tools = { "github:Fission-AI/OpenSpec" = { version = "2.2.0", github_attestations = false } }
openspec validate --all --strict --no-interactive
