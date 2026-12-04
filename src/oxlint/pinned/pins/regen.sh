#!/bin/sh
# Writes the pins of one release, from the npm registry.
# Each archive must first match the registry's published sha512.
# Run from this directory, then add the release to `../mod.rs`:
#   sh regen.sh 1.90.0 7.0.2005 7.0.0-dev.20260707.2
set -eu
oxlint=$1
tsgolint=$2
tsgo=$3
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# pin NAME VERSION writes NAME@VERSION.sha256, scope `@` dropped, `/` as `+`.
# Line one: the archive's sha512. Then each file's sha256, sorted.
pin() {
  base=${1##*/}
  curl -q -sS --fail --proto =https --max-time 120 -o "$work/a.tgz" \
    "https://registry.npmjs.org/$1/-/$base-$2.tgz"
  curl -q -sS --fail --proto =https --max-time 60 -o "$work/meta.json" \
    "https://registry.npmjs.org/$1/$2"
  if tar -tvzf "$work/a.tgz" | cut -c1 | grep -qv -- -; then
    echo "$1@$2: the archive holds more than regular files" >&2
    exit 1
  fi
  rm -rf "$work/x"
  mkdir "$work/x"
  tar -xzf "$work/a.tgz" -C "$work/x"
  out="$(printf %s "$1" | sed 's|^@||; s|/|+|')@$2.sha256"
  node -e '
    const crypto = require("node:crypto");
    const fs = require("node:fs");
    const path = require("node:path");
    const [archive, meta, root, name] = process.argv.slice(1);
    const bytes = fs.readFileSync(archive);
    const integrity = "sha512-" + crypto.createHash("sha512").update(bytes).digest("base64");
    if (JSON.parse(fs.readFileSync(meta, "utf8")).dist.integrity !== integrity) {
      throw new Error(`${name}: the archive differs from the registry integrity`);
    }
    const files = [];
    const walk = (dir) => {
      for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
        const full = path.join(dir, entry.name);
        if (entry.isDirectory()) walk(full);
        else files.push(path.relative(root, full));
      }
    };
    walk(root);
    const lines = [crypto.createHash("sha512").update(bytes).digest("hex") + "  " + name];
    for (const file of files.sort()) {
      const digest = crypto.createHash("sha256").update(fs.readFileSync(path.join(root, file)));
      lines.push(digest.digest("hex") + "  " + file);
    }
    process.stdout.write(lines.join("\n") + "\n");
  ' "$work/a.tgz" "$work/meta.json" "$work/x/package" "$base-$2.tgz" > "$out"
  echo "$out"
}

pin oxlint "$oxlint"
pin @typescript/native-preview "$tsgo"
for platform in darwin-arm64 darwin-x64 linux-x64-gnu linux-arm64-gnu; do
  pin "@oxlint/binding-$platform" "$oxlint"
done
for platform in darwin-arm64 darwin-x64 linux-x64 linux-arm64; do
  pin "@oxlint-tsgolint/$platform" "$tsgolint"
  pin "@typescript/native-preview-$platform" "$tsgo"
done
