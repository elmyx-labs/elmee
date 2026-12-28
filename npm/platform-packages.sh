#!/bin/sh
# Turns the release archives in DIST into one npm package per platform under OUT, each holding the
# binary alone: npm installs the one whose os and cpu match, and npm/elmee.js runs it.
set -eu
dist=$1 out=$2
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)

package() { # target, npm os, npm cpu
	name=elmee-$2-$3
	mkdir -p "$out/$name"
	tar -xzf "$dist/elmee-$1.tar.gz" -C "$out/$name" elmee
	chmod 755 "$out/$name/elmee"
	cp LICENSE "$out/$name/"
	cat >"$out/$name/package.json" <<JSON
{
  "name": "@elmyx-labs/$name",
  "version": "$version",
  "description": "The elmee binary for $2 $3; install @elmyx-labs/elmee instead.",
  "license": "Apache-2.0",
  "repository": "github:elmyx-labs/elmee",
  "os": ["$2"],
  "cpu": ["$3"],
  "publishConfig": { "access": "public" }
}
JSON
}

package aarch64-apple-darwin darwin arm64
package x86_64-apple-darwin darwin x64
package aarch64-unknown-linux-musl linux arm64
package x86_64-unknown-linux-musl linux x64
