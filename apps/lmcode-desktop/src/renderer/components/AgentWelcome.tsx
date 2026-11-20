import { greeting } from '@/lib/greeting'

export function AgentWelcome() {
  return (
    <div data-ui="welcome" className="mb-5">
      <h2
        className="text-[28px] font-semibold leading-tight tracking-[-0.025em] text-[var(--lm-text-primary)]"
      >
        {greeting()}，今天想做什么？
      </h2>
    </div>
  )
}
