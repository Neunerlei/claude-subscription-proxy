// Pre-commit hook of TriPSs/conventional-changelog-action. The workflow
// .github/workflows/release.yml names this file in its input `pre-commit`.
//
// Why this hook exists: the action bumps the version in Cargo.toml (its
// `version-file`). Cargo.lock holds the version of the crate too, and each
// build of this repository runs with `--locked`: cargo stops when the two
// files disagree. The action does not know the layout of Cargo.lock. This
// hook copies the new version into the entry of the crate. The action runs
// the hook before `git add .` and the release commit, so Cargo.lock is part
// of that commit.
//
// JavaScript concepts that this file uses:
//   - CommonJS: `exports.preCommit` is the one function that the action
//     calls (`require` of a `.js` file gives this object).
//   - `fs.readFileSync` and `fs.writeFileSync`: the whole file as one string.
//   - A regular expression with three groups, and a function as the
//     replacement of `String.replace`: the function returns the new text.
//
// The contract of the action for this hook: a CommonJS module with no
// dependency, one export, no return value. The action hands over one
// object: `{ tag, version }`, for example `{ tag: 'v2.1.0', version: '2.1.0' }`.

'use strict'

const fs = require('node:fs')
const path = require('node:path')

// The name of the crate. It is the `name` of the entry in Cargo.lock.
const CRATE_NAME = 'claude-subscription-proxy'

/**
 * Copies the new version of the crate into Cargo.lock.
 *
 * @param {{tag: string, version: string}} props - The release that the action makes: `tag` is `v<version>`, `version` is the new version of the crate.
 * @returns {void} Nothing. The function writes Cargo.lock, or it throws.
 */
exports.preCommit = ({ version }) => {
  // The action runs in the workspace of the runner. The fallback is for a
  // run by hand from the root of the repository.
  const root = process.env.GITHUB_WORKSPACE || process.cwd()
  const lockPath = path.join(root, 'Cargo.lock')
  const lock = fs.readFileSync(lockPath, 'utf8')

  // The entry of a package in Cargo.lock: the header of its table, then its
  // name, then its version. Group 1 keeps the two lines and the start of the
  // third, group 2 is the old version, group 3 is the closing quote. The
  // line break can be LF or CRLF.
  const entry = new RegExp(
    `(\\[\\[package\\]\\]\\r?\\nname = "${CRATE_NAME}"\\r?\\nversion = ")([^"]*)(")`
  )

  const next = lock.replace(entry, (_match, before, _oldVersion, after) => {
    return `${before}${version}${after}`
  })

  // No change means: the entry was not found. Stop here. A release with a
  // Cargo.lock that disagrees with Cargo.toml would stop every build.
  if (next === lock) {
    throw new Error(
      `Cargo.lock has no entry with name = "${CRATE_NAME}" and a version line. The release stops here.`
    )
  }

  fs.writeFileSync(lockPath, next)
  console.log(`Cargo.lock: the version of "${CRATE_NAME}" is now ${version}.`)
}
