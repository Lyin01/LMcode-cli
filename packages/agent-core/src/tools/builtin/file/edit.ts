/**
 * EditTool — exact string replacement in a file.
 *
 * Replaces the first occurrence of `old_string` with `new_string` by
 * default. When `replace_all` is true, replaces all occurrences.
 * Errors when `old_string` is not found or not unique (when
 * `replace_all=false`). Path access policy is resolved before any
 * Jian I/O.
 */

import type { Jian } from '@lmcode-cli/jian';
import { z } from 'zod';

import type { BuiltinTool } from '../../../agent/tool';
import { ToolAccesses } from '../../../loop/tool-access';
import type { ExecutableToolResult, ToolExecution } from '../../../loop/types';
import { pinPhysicalParentDirectory } from '../../policies/path-access';
import { toInputJsonSchema } from '../../support/input-schema';
import { literalRulePattern, matchesPathRuleSubject } from '../../support/rule-match';
import type { WorkspaceConfig } from '../../support/workspace';
import { resolveFileMutation } from './file-mutation';
import {
  diagnoseOldStringMismatch,
  findOccurrenceLineNumbers,
  replaceExact,
} from './replace-exact';
import { materializeModelText, toModelTextView, computeAnchor } from './line-endings';
import EDIT_DESCRIPTION from './edit.md';

const S_IFMT = 0o170000;
const S_IFREG = 0o100000;
const MAX_EDITABLE_FILE_BYTES = 50 * 1024 * 1024;

// `old_string` must be non-empty: the non-replace_all branch walks
// occurrences with `content.indexOf("", pos)`, which would loop forever
// on an empty search string.
export const EditInputSchema = z.object({
  path: z
    .string()
    .describe(
      'Path to the text file to edit. Relative paths resolve against the working directory; a path outside the working directory must be absolute.',
    ),
  old_string: z
    .string()
    .min(1)
    .describe(
      'Exact content to replace from the Read output view, without the line-number prefix. Use LF for pure CRLF files; use actual \\r escapes where Read shows \\r.',
    ),
  new_string: z
    .string()
    .describe(
      'Replacement text in the same Read output view. LF is written back as CRLF only for pure CRLF files.',
    ),
  replace_all: z
    .boolean()
    .optional()
    .describe('Set true only when every occurrence of old_string should be replaced.'),
  anchor: z
    .string()
    .optional()
    .describe(
      'Content anchor from the most recent Read of this file. When provided, Edit verifies the file content has not changed before applying the replacement.',
    ),
});

export type EditInput = z.Infer<typeof EditInputSchema>;

export class EditTool implements BuiltinTool<EditInput> {
  readonly name = 'Edit' as const;
  readonly description = EDIT_DESCRIPTION;
  readonly parameters: Record<string, unknown> = toInputJsonSchema(EditInputSchema);

  constructor(
    private readonly jian: Jian,
    private readonly workspace: WorkspaceConfig,
  ) {}

  async resolveExecution(args: EditInput): Promise<ToolExecution> {
    const { path, run } = await resolveFileMutation(args.path, this.jian, this.workspace);
    return {
      accesses: ToolAccesses.readWriteFile(path),
      description: `Editing ${args.path}`,
      display: {
        kind: 'file_io',
        operation: 'edit',
        path,
        before: args.old_string,
        after: args.new_string,
      },
      approvalRule: literalRulePattern(this.name, path),
      matchesRule: (ruleArgs) =>
        matchesPathRuleSubject(ruleArgs, path, {
          cwd: this.workspace.workspaceDir,
          pathClass: this.jian.pathClass(),
          homeDir: this.jian.gethome(),
        }),
      execute: ({ signal }) => run(signal, (safePath) => this.execution(args, safePath)),
    };
  }

  private async execution(args: EditInput, safePath: string): Promise<ExecutableToolResult> {
    if (args.old_string === args.new_string) {
      return {
        isError: true,
        output: 'No changes to make: old_string and new_string are exactly the same.',
      };
    }

    try {
      const preflightError = await checkEditableRegularFile(this.jian, safePath, args.path);
      if (preflightError !== undefined) {
        return { isError: true, output: preflightError };
      }
      const raw = await this.jian.readText(safePath);
      const modelView = toModelTextView(raw);
      const content = modelView.text;
      const replaceAll = args.replace_all ?? false;

      if (args.anchor !== undefined) {
        const currentAnchor = computeAnchor(content);
        if (currentAnchor !== args.anchor) {
          return {
            isError: true,
            output: `File has changed since last read. The anchor no longer matches (expected ${args.anchor}, got ${currentAnchor}). Please re-read the file and retry.`,
          };
        }
      }

      const oldStr =
        modelView.lineEndingStyle === 'crlf'
          ? args.old_string.replaceAll('\r\n', '\n')
          : args.old_string;
      const newStr =
        modelView.lineEndingStyle === 'crlf'
          ? args.new_string.replaceAll('\r\n', '\n')
          : args.new_string;
      if (oldStr === newStr) {
        return {
          isError: true,
          output: 'No changes to make: old_string and new_string are exactly the same.',
        };
      }

      const { text, count } = replaceExact(content, oldStr, newStr, replaceAll);
      if (count === 0) {
        const hint = diagnoseOldStringMismatch(content, oldStr);
        return {
          isError: true,
          output: `old_string not found in ${args.path}. The file contents may be out of date. Please use the Read Tool to reload the content.${hint}`,
        };
      }
      if (!replaceAll && count > 1) {
        const lineNumbers = findOccurrenceLineNumbers(content, oldStr, 10);
        const lineInfo =
          lineNumbers.length > 0 ? ` at lines ${lineNumbers.join(', ')}` : '';
        return {
          isError: true,
          output:
            `old_string is not unique in ${args.path} (found ${String(count)} occurrences${lineInfo}). ` +
            'To replace every occurrence, set replace_all=true. To replace only one occurrence, include more surrounding context in old_string.',
        };
      }

      await pinPhysicalParentDirectory(safePath, { jian: this.jian });
      await this.jian.writeText(
        safePath,
        materializeModelText(text, modelView.lineEndingStyle),
      );
      const unit = replaceAll ? 'occurrences' : 'occurrence';
      const newAnchor = computeAnchor(text);
      return { output: `Replaced ${String(count)} ${unit} in ${args.path} (Anchor: ${newAnchor})` };
    } catch (error) {
      const code = (error as { code?: unknown } | null)?.code;
      if (code === 'ENOENT') {
        return {
          isError: true,
          output: `File does not exist: ${args.path}. Use Write to create a new file.`,
        };
      }
      if (code === 'EISDIR') {
        return { isError: true, output: `${args.path} is not a file.` };
      }
      return {
        isError: true,
        output: error instanceof Error ? error.message : String(error),
      };
    }
  }
}

export async function checkEditableRegularFile(
  jian: Pick<Jian, 'stat'>,
  safePath: string,
  displayPath: string,
): Promise<string | undefined> {
  try {
    const st = await jian.stat(safePath);
    if (st.stMode > 0 && (st.stMode & S_IFMT) !== S_IFREG) {
      return `${displayPath} is not a regular file.`;
    }
    if (typeof st.stSize === 'number' && st.stSize > MAX_EDITABLE_FILE_BYTES) {
      return `${displayPath} is too large to edit (${String(st.stSize)} bytes; max ${String(MAX_EDITABLE_FILE_BYTES)} bytes).`;
    }
  } catch (error: unknown) {
    const code = (error as { code?: unknown } | null)?.code;
    if (code === 'ENOENT' || code === 'EISDIR' || code === 'EACCES' || code === 'EPERM') {
      throw error;
    }
    // Ignore unmocked stat in unit test fakes.
  }
  return undefined;
}
