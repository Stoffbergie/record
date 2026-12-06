import type { AppSession, AppUsage } from '@record/types'
import { createMemo, createResource, createSignal, For, onMount, Show } from 'solid-js'
import {
  addExclusion,
  getAppAverages,
  getAppIcon,
  getAppProjects,
  getAppSessions,
} from '../lib/api'

function formatDuration(secs: number): string {
  if (secs < 60) return `${secs}s`
  const h = Math.floor(secs / 3600)
  const m = Math.floor((secs % 3600) / 60)
  if (h > 0) return `${h}h ${m}m`
  return `${m}m`
}

function formatTimeShort(date: Date): string {
  return date.toLocaleTimeString('en-US', {
    hour: 'numeric',
    minute: '2-digit',
    hour12: true,
  })
}

function formatHour(timestamp: number): string {
  const date = new Date(timestamp)
  const hour = date.getHours()
  let label = String(hour % 12 || 12)
  if (date.getMinutes() > 0) label += `:${String(date.getMinutes()).padStart(2, '0')}`
  return `${label}${hour < 12 ? 'a' : 'p'}`
}

function startOfHour(timestamp: number): number {
  const date = new Date(timestamp)
  const minutes = date.getMinutes() * 60_000
  const seconds = date.getSeconds() * 1_000
  return timestamp - minutes - seconds - date.getMilliseconds()
}

function AppIcon(props: { bundleId: string; size?: number }) {
  const [src, setSrc] = createSignal<string | null>(null)
  const size = () => props.size ?? 32

  onMount(async () => {
    const b64 = await getAppIcon(props.bundleId)
    if (b64) setSrc(`data:image/png;base64,${b64}`)
  })

  return (
    <Show
      when={src()}
      fallback={
        <div class="app-icon-placeholder">
          <svg width={size()} height={size()} viewBox="0 0 20 20" fill="none">
            <rect x="2" y="2" width="16" height="16" rx="4" fill="currentColor" opacity="0.15" />
          </svg>
        </div>
      }
    >
      <img class="app-icon" src={src()!} alt="" width={size()} height={size()} />
    </Show>
  )
}

function Timeline(props: { sessions: AppSession[]; date: Date }) {
  const [hovered, setHovered] = createSignal<number | null>(null)

  const range = createMemo(() => {
    const dayStart = new Date(props.date)
    dayStart.setHours(0, 0, 0, 0)
    const dayEnd = new Date(dayStart)
    dayEnd.setDate(dayEnd.getDate() + 1)
    dayEnd.setHours(0, 0, 0, 0)
    const sessions = props.sessions
    if (sessions.length === 0) return { start: dayStart.getTime(), end: dayEnd.getTime() }

    let earliest = Infinity
    let latest = -Infinity
    for (const s of sessions) {
      const st = new Date(s.started_at).getTime()
      const et = new Date(s.ended_at).getTime()
      if (st < earliest) earliest = st
      if (et > latest) latest = et
    }
    const now = Date.now()
    if (now >= dayStart.getTime() && now < dayEnd.getTime()) latest = Math.max(latest, now)

    const start = startOfHour(earliest) - 3_600_000
    const end = startOfHour(latest) + 7_200_000

    return {
      start: Math.max(dayStart.getTime(), start),
      end: Math.min(dayEnd.getTime(), end),
    }
  })

  const blocks = createMemo(() => {
    const { start: rangeStart, end: rangeEnd } = range()
    const duration = rangeEnd - rangeStart

    return props.sessions.map((s, i) => {
      const start = new Date(s.started_at)
      const end = new Date(s.ended_at)
      const left = Math.max(0, ((start.getTime() - rangeStart) / duration) * 100)
      const width = Math.max(0.5, ((end.getTime() - start.getTime()) / duration) * 100)
      return {
        left,
        width,
        index: i,
        timeRange: `${formatTimeShort(start)} \u2013 ${formatTimeShort(end)}`,
        duration: formatDuration(s.duration_secs),
        project: s.project ?? null,
        detail: s.detail ?? null,
      }
    })
  })

  const hourMarks = createMemo(() => {
    const { start, end } = range()
    const duration = end - start
    const totalHours = duration / 3_600_000
    const marks: { label: string; left: number }[] = []
    let step = 3_600_000
    if (totalHours > 12) step *= 3
    else if (totalHours > 6) step *= 2
    for (let timestamp = start; timestamp <= end; timestamp += step) {
      marks.push({
        label: formatHour(timestamp),
        left: ((timestamp - start) / duration) * 100,
      })
    }
    return marks
  })

  const hoveredBlock = createMemo(() => {
    const idx = hovered()
    if (idx === null) return null
    return blocks()[idx] ?? null
  })

  return (
    // biome-ignore lint/a11y/noStaticElementInteractions: timeline hover is decorative
    <div class="timeline" onMouseLeave={() => setHovered(null)}>
      <div class="timeline-track">
        <For each={blocks()}>
          {(block) => (
            // biome-ignore lint/a11y/noStaticElementInteractions: timeline block hover tooltip
            <div
              class="timeline-block"
              classList={{ 'timeline-block-active': hovered() === block.index }}
              style={{ left: `${block.left}%`, width: `${block.width}%` }}
              onMouseEnter={() => setHovered(block.index)}
            />
          )}
        </For>
      </div>
      <Show when={hoveredBlock()}>
        {(block) => (
          <div
            class="timeline-tooltip"
            style={{
              left: block().left > 60 ? 'auto' : `${block().left}%`,
              right: block().left > 60 ? `${100 - block().left - block().width}%` : 'auto',
              'max-width':
                block().left > 60 ? `${block().left + block().width}%` : `${100 - block().left}%`,
            }}
          >
            <span class="timeline-tooltip-time mono">{block().timeRange}</span>
            <span class="timeline-tooltip-duration mono">{block().duration}</span>
            <Show when={block().project}>
              <span class="timeline-tooltip-project">{block().project}</span>
            </Show>
            <Show when={block().detail}>
              <span class="timeline-tooltip-detail">{block().detail}</span>
            </Show>
          </div>
        )}
      </Show>
      <div class="timeline-labels">
        <For each={hourMarks()}>
          {(mark) => (
            <span class="timeline-hour mono" style={{ left: `${mark.left}%` }}>
              {mark.label}
            </span>
          )}
        </For>
      </div>
    </div>
  )
}

interface IgnoreModalProps {
  appName: string
  bundleId: string
  onClose: () => void
  onIgnored: () => void
}

function IgnoreModal(props: IgnoreModalProps) {
  const handleIgnore = async (hours?: number) => {
    let expiresAt: string | undefined
    if (hours) {
      const d = new Date()
      d.setHours(d.getHours() + hours)
      expiresAt = d.toISOString()
    }
    await addExclusion(props.bundleId, props.appName, expiresAt)
    props.onIgnored()
  }

  return (
    <div class="modal-overlay" role="dialog" onClick={props.onClose} onKeyDown={props.onClose}>
      {/* biome-ignore lint/a11y/useKeyWithClickEvents: modal stop propagation */}
      <div class="modal" role="dialog" onClick={(e) => e.stopPropagation()}>
        <h3 class="modal-title">Ignore {props.appName}?</h3>
        <p class="modal-desc">This app won't appear in your activity tracking.</p>
        <div class="modal-actions">
          <button type="button" class="modal-btn" onClick={() => handleIgnore(1)}>
            For 1 hour
          </button>
          <button type="button" class="modal-btn" onClick={() => handleIgnore(4)}>
            For 4 hours
          </button>
          <button type="button" class="modal-btn modal-btn-accent" onClick={() => handleIgnore()}>
            Always
          </button>
          <button type="button" class="modal-btn modal-btn-dim" onClick={props.onClose}>
            Cancel
          </button>
        </div>
      </div>
    </div>
  )
}

interface Props {
  app: AppUsage
  date: Date
  onBack: () => void
}

export default function AppDetailView(props: Props) {
  const [showIgnore, setShowIgnore] = createSignal(false)
  const [sessions] = createResource(
    () => ({ bundleId: props.app.bundle_id, date: props.date }),
    ({ bundleId, date }) => getAppSessions(date, bundleId),
  )
  const [averages] = createResource(
    () => ({ bundleId: props.app.bundle_id, date: props.date }),
    ({ bundleId, date }) => getAppAverages(date, bundleId),
  )
  const [projects] = createResource(
    () => ({ bundleId: props.app.bundle_id, date: props.date }),
    ({ bundleId, date }) => getAppProjects(date, bundleId),
  )

  const stats = createMemo(() => {
    const s = sessions()
    if (!s || s.length === 0) return null
    const longest = Math.max(...s.map((x) => x.duration_secs))
    let earliest = new Date(s[0].started_at)
    let latest = new Date(s[0].ended_at)
    for (const sess of s) {
      const st = new Date(sess.started_at)
      const et = new Date(sess.ended_at)
      if (st < earliest) earliest = st
      if (et > latest) latest = et
    }
    return {
      sessions: s.length,
      longest,
      firstUsed: earliest.toLocaleTimeString('en-US', {
        hour: 'numeric',
        minute: '2-digit',
        hour12: true,
      }),
      lastUsed: latest.toLocaleTimeString('en-US', {
        hour: 'numeric',
        minute: '2-digit',
        hour12: true,
      }),
    }
  })

  return (
    <div class="app-detail-view">
      <header class="app-detail-header">
        <button type="button" class="app-detail-back" onClick={props.onBack}>
          <svg width="14" height="14" viewBox="0 0 16 16" fill="none">
            <path
              d="M10 3L5 8l5 5"
              stroke="currentColor"
              stroke-width="1.5"
              stroke-linecap="round"
              stroke-linejoin="round"
            />
          </svg>
        </button>
        <AppIcon bundleId={props.app.bundle_id} size={28} />
        <div class="app-detail-title">
          <h1>{props.app.app_name}</h1>
          <span class="app-detail-subtitle mono">{formatDuration(props.app.total_secs)}</span>
        </div>
        <div class="app-detail-spacer" />
        <button
          type="button"
          class="app-detail-ignore"
          onClick={() => setShowIgnore(true)}
          title="Ignore this app"
        >
          <svg width="14" height="14" viewBox="0 0 16 16" fill="none">
            <circle cx="8" cy="8" r="6.5" stroke="currentColor" stroke-width="1.5" />
            <line
              x1="3.5"
              y1="12.5"
              x2="12.5"
              y2="3.5"
              stroke="currentColor"
              stroke-width="1.5"
              stroke-linecap="round"
            />
          </svg>
        </button>
      </header>

      <Show
        when={sessions() && sessions()!.length > 0}
        fallback={<div class="today-empty">No sessions recorded today.</div>}
      >
        <Timeline sessions={sessions()!} date={props.date} />

        <Show when={stats()}>
          {(s) => (
            <div class="detail-stats">
              <div class="detail-stat">
                <span class="detail-stat-label">Sessions</span>
                <span class="detail-stat-value mono">{s().sessions}</span>
              </div>
              <div class="detail-stat">
                <span class="detail-stat-label">Longest</span>
                <span class="detail-stat-value mono">{formatDuration(s().longest)}</span>
              </div>
              <div class="detail-stat">
                <span class="detail-stat-label">First used</span>
                <span class="detail-stat-value mono">{s().firstUsed}</span>
              </div>
              <div class="detail-stat">
                <span class="detail-stat-label">Last used</span>
                <span class="detail-stat-value mono">{s().lastUsed}</span>
              </div>
              <Show when={averages()}>
                {(avg) => (
                  <>
                    <div class="detail-stat">
                      <span class="detail-stat-label">7 day avg</span>
                      <span class="detail-stat-value mono">
                        {formatDuration(Math.round(avg()[0]))}
                      </span>
                    </div>
                    <div class="detail-stat">
                      <span class="detail-stat-label">30 day avg</span>
                      <span class="detail-stat-value mono">
                        {formatDuration(Math.round(avg()[1]))}
                      </span>
                    </div>
                  </>
                )}
              </Show>
            </div>
          )}
        </Show>

        <Show when={projects() && projects()!.length > 0}>
          <div class="project-breakdown">
            <h3 class="project-breakdown-title">Projects</h3>
            <For each={projects()!}>
              {(project) => {
                const maxSecs = () => Math.max(...(projects() ?? []).map((p) => p.total_secs), 1)
                const pct = () => (project.total_secs / maxSecs()) * 100
                return (
                  <div class="project-row">
                    <div class="project-row-header">
                      <span class="project-name">{project.project}</span>
                      <span class="project-duration mono">
                        {formatDuration(project.total_secs)}
                      </span>
                    </div>
                    <div class="project-bar-track">
                      <div class="project-bar-fill" style={{ width: `${pct()}%` }} />
                    </div>
                    <Show when={project.details.length > 0}>
                      <div class="project-details">
                        <For each={project.details}>
                          {(detail) => (
                            <div class="project-detail-row">
                              <span class="project-detail-label">{detail.label}</span>
                              <span class="project-detail-duration mono">
                                {formatDuration(detail.total_secs)}
                              </span>
                            </div>
                          )}
                        </For>
                      </div>
                    </Show>
                  </div>
                )
              }}
            </For>
          </div>
        </Show>
      </Show>

      <Show when={showIgnore()}>
        <IgnoreModal
          appName={props.app.app_name}
          bundleId={props.app.bundle_id}
          onClose={() => setShowIgnore(false)}
          onIgnored={props.onBack}
        />
      </Show>
    </div>
  )
}
