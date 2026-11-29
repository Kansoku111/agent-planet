# Third-party material in ad-codex

## Codex (OpenAI)

- Source: https://github.com/openai/codex, version 0.169.0 (npm `@openai/codex`)
- License: Apache-2.0

What is included:

- `schema/`: JSON Schemas of the app-server protocol, written by the bundled
  executable itself (`codex app-server generate-json-schema --experimental`),
  unchanged. Only the tests read them.

No Codex source code is copied. The app downloads the unchanged `@openai/codex`
package with npm and runs its executable as a separate process.
