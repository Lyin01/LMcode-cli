import { normalize } from 'pathe';
import type { Agent } from '../..';
import type { PermissionPolicy, PermissionPolicyContext, PermissionPolicyResult } from '../types';
import { hasUnrestrictedAccess, writeFileAccesses } from './file-access-ask';

export function isSamePlanFilePath(
  candidatePath: string,
  planFilePath: string,
  pathClass: 'win32' | 'posix',
): boolean {
  if (candidatePath === planFilePath) return true;
  const a = normalize(candidatePath);
  const b = normalize(planFilePath);
  return pathClass === 'win32' ? a.toLowerCase() === b.toLowerCase() : a === b;
}

export class PlanModeGuardDenyPermissionPolicy implements PermissionPolicy {
  readonly name = 'plan-mode-guard-deny';

  constructor(private readonly agent: Agent) {}

  evaluate(context: PermissionPolicyContext): PermissionPolicyResult | undefined {
    if (!this.agent.planMode.isActive) return;

    const toolName = context.toolCall.name;

    // Gate on declared file write accesses instead of a tool-name list so
    // MultiEdit (and any future write tool) cannot slip past the guard.
    const writeAccesses = writeFileAccesses(context);
    if (writeAccesses.length > 0) {
      const planFilePath = this.agent.planMode.planFilePath;
      if (planFilePath !== null) {
        const pathClass =
          typeof this.agent.jian?.pathClass === 'function'
            ? this.agent.jian.pathClass()
            : process.platform === 'win32'
              ? 'win32'
              : 'posix';
        if (writeAccesses.every((access) => isSamePlanFilePath(access.path, planFilePath, pathClass))) {
          return;
        }
      }
      return {
        kind: 'deny',
        message: planModeWriteDeniedMessage(planFilePath),
      };
    }

    if (toolName === 'WolfPack' && hasUnrestrictedAccess(context)) {
      return {
        kind: 'deny',
        message:
          'Write-capable WolfPack subagents are not available in plan mode. Use read-only subagent types (explore/plan) or call ExitPlanMode first.',
      };
    }

    if (toolName === 'TaskStop') {
      return {
        kind: 'deny',
        message:
          'TaskStop is not available in plan mode. Call ExitPlanMode to exit plan mode before stopping a background task.',
      };
    }

    if (toolName === 'CronCreate' || toolName === 'CronDelete') {
      return {
        kind: 'deny',
        message:
          `${toolName} is not available in plan mode because it would mutate scheduled work that runs after plan exit. Call ExitPlanMode first.`,
      };
    }

    return;
  }
}

function planModeWriteDeniedMessage(planFilePath: string | null): string {
  return (
    `Plan mode is active. You may only write to the current plan file: ${planFilePath ?? '(no plan file selected yet)'}. ` +
    'Call ExitPlanMode to exit plan mode before editing other files.'
  );
}
