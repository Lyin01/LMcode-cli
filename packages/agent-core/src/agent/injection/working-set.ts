import { DynamicInjector } from './injector';

export class WorkingSetInjector extends DynamicInjector {
  readonly injectionVariant = 'working-set';
  private lastInjectedKey = '';

  protected getInjection(): string | undefined {
    const paths = this.agent.workingSet.getPaths();
    if (paths.length === 0) return undefined;

    const key = paths.join('\0');
    if (key === this.lastInjectedKey) return undefined;
    this.lastInjectedKey = key;

    return [
      '当前任务可能涉及以下文件：',
      ...paths.map((p) => `- ${p}`),
      '',
      '优先检查这些文件，避免重复读取未修改文件。',
    ].join('\n');
  }

  override onContextClear(): void {
    this.lastInjectedKey = '';
    super.onContextClear();
  }

  override onContextCompacted(compactedCount: number): void {
    this.lastInjectedKey = '';
    super.onContextCompacted(compactedCount);
  }
}
