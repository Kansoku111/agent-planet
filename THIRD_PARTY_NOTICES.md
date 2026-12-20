# Third-party notices

## OpenAI Codex (Apache-2.0)

Parts of `crates/ad-sandbox/src/windows/` are copied and modified from OpenAI
Codex, https://github.com/openai/codex, commit
`065e18b04021008e2e7d504db8dc50275f589f73` (2026-11-28), licensed under the
Apache License, Version 2.0. Each derived file says so at its top and that it
was modified.

| File here | Derived from (under `codex-rs/`) |
|---|---|
| `src/windows/token.rs` | `windows-sandbox-rs/src/token.rs` |
| `src/windows/acl.rs` | `windows-sandbox-rs/src/acl.rs` |
| `src/windows/process.rs` | `windows-sandbox-rs/src/process.rs`, `proc_thread_attr.rs`, `winutil.rs`; the job object after `utils/pty` |

The overall design (a write-restricted token plus capability SIDs granted on
the writable folders) is that of Codex's unelevated Windows sandbox.

`crates/ad-codex/schema/` holds the JSON Schemas of the app-server protocol of
Codex 0.177.4, written unchanged by the bundled executable
(`codex app-server generate-json-schema --experimental`); only tests read them.

Upstream `NOTICE` (the part about the Ratatui library applies to Codex's
terminal UI, none of which is included here):

> OpenAI Codex
> Copyright 2025 OpenAI

The names OpenAI and Codex are trademarks; the license grants no right to use
them (section 6).

### Apache License 2.0

```text
                                 Apache License
                           Version 2.0, January 2004
                        http://www.apache.org/licenses/

TERMS AND CONDITIONS FOR USE, REPRODUCTION, AND DISTRIBUTION

1.  Definitions.

    "License" shall mean the terms and conditions for use, reproduction,
    and distribution as defined by Sections 1 through 9 of this document.

    "Licensor" shall mean the copyright owner or entity authorized by
    the copyright owner that is granting the License.

    "Legal Entity" shall mean the union of the acting entity and all
    other entities that control, are controlled by, or are under common
    control with that entity. For the purposes of this definition,
    "control" means (i) the power, direct or indirect, to cause the
    direction or management of such entity, whether by contract or
    otherwise, or (ii) ownership of fifty percent (50%) or more of the
    outstanding shares, or (iii) beneficial ownership of such entity.

    "You" (or "Your") shall mean an individual or Legal Entity
    exercising permissions granted by this License.

    "Source" form shall mean the preferred form for making modifications,
    including but not limited to software source code, documentation
    source, and configuration files.

    "Object" form shall mean any form resulting from mechanical
    transformation or translation of a Source form, including but
    not limited to compiled object code, generated documentation,
    and conversions to other media types.

    "Work" shall mean the work of authorship, whether in Source or
    Object form, made available under the License, as indicated by a
    copyright notice that is included in or attached to the work
    (an example is provided in the Appendix below).

    "Derivative Works" shall mean any work, whether in Source or Object
    form, that is based on (or derived from) the Work and for which the
    editorial revisions, annotations, elaborations, or other modifications
    represent, as a whole, an original work of authorship. For the purposes
    of this License, Derivative Works shall not include works that remain
    separable from, or merely link (or bind by name) to the interfaces of,
    the Work and Derivative Works thereof.

    "Contribution" shall mean any work of authorship, including
    the original version of the Work and any modifications or additions
    to that Work or Derivative Works thereof, that is intentionally
    submitted to Licensor for inclusion in the Work by the copyright owner
    or by an individual or Legal Entity authorized to submit on behalf of
    the copyright owner. For the purposes of this definition, "submitted"
    means any form of electronic, verbal, or written communication sent
    to the Licensor or its representatives, including but not limited to
    communication on electronic mailing lists, source code control systems,
    and issue tracking systems that are managed by, or on behalf of, the
    Licensor for the purpose of discussing and improving the Work, but
    excluding communication that is conspicuously marked or otherwise
    designated in writing by the copyright owner as "Not a Contribution."

    "Contributor" shall mean Licensor and any individual or Legal Entity
    on behalf of whom a Contribution has been received by Licensor and
    subsequently incorporated within the Work.

2.  Grant of Copyright License. Subject to the terms and conditions of
    this License, each Contributor hereby grants to You a perpetual,
    worldwide, non-exclusive, no-charge, royalty-free, irrevocable
    copyright license to reproduce, prepare Derivative Works of,
    publicly display, publicly perform, sublicense, and distribute the
    Work and such Derivative Works in Source or Object form.

3.  Grant of Patent License. Subject to the terms and conditions of
    this License, each Contributor hereby grants to You a perpetual,
    worldwide, non-exclusive, no-charge, royalty-free, irrevocable
    (except as stated in this section) patent license to make, have made,
    use, offer to sell, sell, import, and otherwise transfer the Work,
    where such license applies only to those patent claims licensable
    by such Contributor that are necessarily infringed by their
    Contribution(s) alone or by combination of their Contribution(s)
    with the Work to which such Contribution(s) was submitted. If You
    institute patent litigation against any entity (including a
    cross-claim or counterclaim in a lawsuit) alleging that the Work
    or a Contribution incorporated within the Work constitutes direct
    or contributory patent infringement, then any patent licenses
    granted to You under this License for that Work shall terminate
    as of the date such litigation is filed.

4.  Redistribution. You may reproduce and distribute copies of the
    Work or Derivative Works thereof in any medium, with or without
    modifications, and in Source or Object form, provided that You
    meet the following conditions:

    (a) You must give any other recipients of the Work or
    Derivative Works a copy of this License; and

    (b) You must cause any modified files to carry prominent notices
    stating that You changed the files; and

    (c) You must retain, in the Source form of any Derivative Works
    that You distribute, all copyright, patent, trademark, and
    attribution notices from the Source form of the Work,
    excluding those notices that do not pertain to any part of
    the Derivative Works; and

    (d) If the Work includes a "NOTICE" text file as part of its
    distribution, then any Derivative Works that You distribute must
    include a readable copy of the attribution notices contained
    within such NOTICE file, excluding those notices that do not
    pertain to any part of the Derivative Works, in at least one
    of the following places: within a NOTICE text file distributed
    as part of the Derivative Works; within the Source form or
    documentation, if provided along with the Derivative Works; or,
    within a display generated by the Derivative Works, if and
    wherever such third-party notices normally appear. The contents
    of the NOTICE file are for informational purposes only and
    do not modify the License. You may add Your own attribution
    notices within Derivative Works that You distribute, alongside
    or as an addendum to the NOTICE text from the Work, provided
    that such additional attribution notices cannot be construed
    as modifying the License.

    You may add Your own copyright statement to Your modifications and
    may provide additional or different license terms and conditions
    for use, reproduction, or distribution of Your modifications, or
    for any such Derivative Works as a whole, provided Your use,
    reproduction, and distribution of the Work otherwise complies with
    the conditions stated in this License.

5.  Submission of Contributions. Unless You explicitly state otherwise,
    any Contribution intentionally submitted for inclusion in the Work
    by You to the Licensor shall be under the terms and conditions of
    this License, without any additional terms or conditions.
    Notwithstanding the above, nothing herein shall supersede or modify
    the terms of any separate license agreement you may have executed
    with Licensor regarding such Contributions.

6.  Trademarks. This License does not grant permission to use the trade
    names, trademarks, service marks, or product names of the Licensor,
    except as required for reasonable and customary use in describing the
    origin of the Work and reproducing the content of the NOTICE file.

7.  Disclaimer of Warranty. Unless required by applicable law or
    agreed to in writing, Licensor provides the Work (and each
    Contributor provides its Contributions) on an "AS IS" BASIS,
    WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or
    implied, including, without limitation, any warranties or conditions
    of TITLE, NON-INFRINGEMENT, MERCHANTABILITY, or FITNESS FOR A
    PARTICULAR PURPOSE. You are solely responsible for determining the
    appropriateness of using or redistributing the Work and assume any
    risks associated with Your exercise of permissions under this License.

8.  Limitation of Liability. In no event and under no legal theory,
    whether in tort (including negligence), contract, or otherwise,
    unless required by applicable law (such as deliberate and grossly
    negligent acts) or agreed to in writing, shall any Contributor be
    liable to You for damages, including any direct, indirect, special,
    incidental, or consequential damages of any character arising as a
    result of this License or out of the use or inability to use the
    Work (including but not limited to damages for loss of goodwill,
    work stoppage, computer failure or malfunction, or any and all
    other commercial damages or losses), even if such Contributor
    has been advised of the possibility of such damages.

9.  Accepting Warranty or Additional Liability. While redistributing
    the Work or Derivative Works thereof, You may choose to offer,
    and charge a fee for, acceptance of support, warranty, indemnity,
    or other liability obligations and/or rights consistent with this
    License. However, in accepting such obligations, You may act only
    on Your own behalf and on Your sole responsibility, not on behalf
    of any other Contributor, and only if You agree to indemnify,
    defend, and hold each Contributor harmless for any liability
    incurred by, or claims asserted against, such Contributor by reason
    of your accepting any such warranty or additional liability.

END OF TERMS AND CONDITIONS

APPENDIX: How to apply the Apache License to your work.

      To apply the Apache License to your work, attach the following
      boilerplate notice, with the fields enclosed by brackets "[]"
      replaced with your own identifying information. (Don't include
      the brackets!)  The text should be enclosed in the appropriate
      comment syntax for the file format. We also recommend that a
      file or class name and description of purpose be included on the
      same "printed page" as the copyright notice for easier
      identification within third-party archives.

Copyright 2025 OpenAI

Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at

       http://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
```

## pi-ai (MIT)

`@earendil-works/pi-ai` 1.5.2, https://github.com/earendil-works/pi

| Here | What comes from pi-ai |
|---|---|
| `crates/ad-config/data/models.json` | A trimmed copy of its model definitions (Anthropic, OpenAI Codex, OpenAI, OpenCode Go). It is compiled into the program |
| `crates/ad-config/src/catalog/builtin.rs` | The rule of `getSupportedThinkingLevels` |
| `crates/ad-provider-chat/` | Rewritten with pi-ai as the reference: the history conversion rules, the per-model dialect table (`src/presets.rs`, from the 1.5.2 model data) and the wording that tells context overflow and retryable errors apart |
| `crates/ad-provider-anthropic/` | Rewritten with pi-ai as the reference: the history conversion rules, where `cache_control` goes and the table of model capabilities |
| `crates/ad-provider-openai/` | The request shape, the reading of the response stream and parts of the error classification follow what the previous Agent Desk did through pi-ai |

`crates/ad-config/NOTICE.md` also names the sources of the other files in
`crates/ad-config/data/`.

The 1.5.2 npm package declares the MIT License but contains no LICENSE file.
Both copyright notices below are therefore given: the one that the previous
Agent Desk recorded for pi-ai, and the one in the current upstream LICENSE.

Copyright (c) 2025 Mario Zechner

Copyright (c) 2026 Earendil Inc.

The permission notice is under "MIT License" below.

## pi (MIT)

pi (pi-mono), https://github.com/badlogic/pi-mono

| Here | What comes from pi |
|---|---|
| `crates/ad-agent/src/run.rs`, `tools.rs`, `agent.rs` | The structure of the agent loop, after `packages/agent` |
| `crates/ad-agent/src/retry.rs` | The text patterns for context overflow and transient errors, after `packages/ai/src/utils/overflow.ts` and `retry.ts` |
| `crates/ad-tools/src/ls.rs` | The limits of its `ls` tool |
| `crates/ad-core/` | The design of the shared types follows pi's agent core |

Copyright (c) 2026 Earendil Inc.

The permission notice is under "MIT License" below.

## DeepSeek Harness (dsh) (MIT)

https://github.com/deepseek-ai/deepseek-harness

| Here | What comes from DeepSeek Harness |
|---|---|
| `crates/ad-agent/src/compaction.rs` | From `dsh-compaction-basic`: the summary instructions, the preamble of the summary message and the choice of what to summarize |
| `crates/ad-agent/src/repetition.rs` | From `dsh-repeat-tool-reminder`: the reminder for repeated tool calls |
| `crates/ad-agent/src/instructions.rs` | From `dsh-agent-instructions`: how instruction files are found, their limits and the text given to the model |
| `crates/ad-tools/` | Tool names, argument names, tool descriptions and the result text the model sees follow `@deepseek-ai/dsh-tool-fs`, `-fs-search`, `-pwsh` and `-bash` as the previous Agent Desk used them, including its own patches. The `details` field has the shape of dsh's `presentationMeta`. dsh has no `ls` tool; ours reuses the format of `read` |
| `crates/ad-mcp/` | The naming of MCP tools (`src/naming.rs`) and the conversion of their results follow `mcp-client` and `dsh-acp`, as do other behaviors listed in the crate's README. The expected values in the naming tests were computed with the functions of dsh 0.2.2-rc.2 |
| `crates/ad-server/src/skills/` | From `dsh-skill-filesystem`, `dsh-skill` and `dsh-tool-skill`: where skills are looked for and in what order, how their frontmatter is read, the skill list and loaded-skill text, the `skill` tool's description and errors, and how `/name` is picked up |
| `crates/ad-server/src/tasks/goal.rs` | From `dsh-goal`, `dsh-goal-round-driver` and `dsh-tool-goal`: how a goal's state moves, the descriptions, permissions and errors of `get_goal` and `update_goal`, and the texts of a round and its wrap-up |

Copyright (c) 2026 DeepSeek

The permission notice is under "MIT License" below.

## Agent Desk (MIT)

Parts of `crates/ad-builtin-mcp/` (the desktop helper script and the desktop, history and browser servers) are copied or ported from the previous Agent Desk, https://github.com/Kansoku111/agent-desk, by the same author under the MIT License.

## Chrome DevTools MCP (Apache-2.0)

`crates/ad-browser/src/tools.json` is a snapshot of the tool definitions returned
by [Chrome DevTools MCP 1.10.1](https://github.com/ChromeDevTools/chrome-devtools-mcp),
Copyright 2025–2026 Google LLC. Agent Planet selects the tools for its startup
options and embeds the definitions in Rust. The trace category list in
`diagnostics.rs` follows the same version. The Apache License 2.0 is reproduced above.

## Programs started as separate processes

These are not linked into Agent Planet; it installs them through npm and runs them. Their licenses come with their packages.

| Package | License | Used for |
|---|---|---|
| `chrome-devtools-mcp` 1.10.1 | Apache-2.0 | On-demand trace analysis and Lighthouse only |
| `agent-desktop` 1.0.2 | Apache-2.0 | UI element tools of the desktop server |
| `@openai/codex` 0.177.4 | Apache-2.0 | GP tasks and image generation |

## MIT License

This permission notice belongs to each of the copyright notices in the
sections "pi-ai", "pi" and "DeepSeek Harness (dsh)" above.

```text
MIT License

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```
