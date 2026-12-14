import { Button, Checkbox, Chip, Disclosure, Dropdown, Label, Popover, Radio, RadioGroup, ScrollShadow, SearchField } from "@heroui/react"
import { Archive, ArrowDownUp, ChevronRight, Ellipsis, Folder, GitFork, Plus, Settings, X } from "lucide-react"
import { useCallback, useEffect, useId, useLayoutEffect, useRef, useState, type KeyboardEvent } from "react"
import { sortKey } from "../components/sidebar-sort"
import { ROOT_BRANCH_ID, type SessionSummary } from "../rpc/protocol"
import { lineDisplayName, type LineView } from "../lines"
import type { ConnectionPhase } from "../rpc/client"
import type { Workspace } from "../stores/sessions"
import { useUiStore } from "../stores/ui"
import { readHiddenBranches, useStoreValue } from "./stores"
import { translate } from "./i18n"

const ui = useUiStore()
const readSort = () => ui.sidebarSortBy

export function titleFor(session: SessionSummary | undefined, fallback?: string): string {
  return session?.title ?? session?.preview ?? fallback ?? translate("sidebar.untitledSession")
}

export type BranchDirectory = { lines: readonly LineView[]; defaultBranchId: string }

function sidebarLineName(line: LineView, names: ReadonlyMap<string, string> | undefined): string {
  return lineDisplayName(line) || (line.rawPurpose ? "" : names?.get(line.id) ?? "")
}

function needsBranchName(line: LineView, fetched: ReadonlyMap<string, string> | undefined): boolean {
  return line.id !== ROOT_BRANCH_ID && !line.rawPurpose && !lineDisplayName(line) && !fetched?.has(line.id) && line.state.kind !== "creation-failed"
}

type DirectoryBranches = {
  branchDirectories: ReadonlyMap<string, BranchDirectory>
  branchErrors: ReadonlyMap<string, string>
  branchNames: ReadonlyMap<string, ReadonlyMap<string, string>>
  forkedSessions: ReadonlySet<string>
  collapsedSessions: ReadonlySet<string>
  toggleSession: (id: string) => void
  loadBranches: (id: string) => void
  loadForkMarker: (id: string) => void
  loadBranchName: (sessionId: string, branchId: string) => void
  openBranch: (sessionId: string, branchId: string) => void
  archiveBranch: (sessionId: string, branchId: string, title: string) => void
  activeBranch: string | undefined
}

type SessionDirectoryProps = DirectoryBranches & {
  workspaces: Workspace[]
  active: string | undefined
  phase: ConnectionPhase
  loaded: boolean
  error: string
  query: string
  setQuery: (query: string) => void
  runningOnly: boolean
  setRunningOnly: (runningOnly: boolean) => void
  select: (id: string) => void
  newSession: (cwd?: string) => void
  archiveSession: (id: string) => void
  openArchive: () => void
  openSettings: () => void
  settingsLabel: string
  activeSurface?: boolean
}

type DirectoryRow = { session: SessionSummary; directory?: BranchDirectory; branches: LineView[] }

export function SessionDirectory({ workspaces, active, phase, loaded, error, query, setQuery, runningOnly, setRunningOnly, select, newSession, archiveSession, openArchive, openSettings, settingsLabel, activeSurface = true, ...branchProps }: SessionDirectoryProps) {
  const sort = useStoreValue(readSort)
  const hiddenBranches = useStoreValue(readHiddenBranches)
  const list = useRef<HTMLDivElement>(null)
  const searchField = useRef<HTMLInputElement>(null)
  const search = query.trim().toLocaleLowerCase()
  useLayoutEffect(() => {
    list.current!.scrollTop = 0
  }, [search, runningOnly, sort])

  const includes = (text: string | undefined) => text?.toLocaleLowerCase().includes(search) ?? false
  const bySort = (left: SessionSummary, right: SessionSummary) => sortKey(right, sort) - sortKey(left, sort)
  const visible = workspaces.flatMap((workspace) => {
    const matchWorkspace = search === "" || includes(workspace.name) || includes(workspace.cwd)
    const matches = (session: SessionSummary) => matchWorkspace || includes(titleFor(session)) || includes(session.preview)
    const rows = [...workspace.sessions].sort(bySort).flatMap((session) => {
      const matchParent = matches(session)
      const directory = branchProps.branchDirectories.get(session.sessionId)
      const names = branchProps.branchNames.get(session.sessionId)
      const lines = directory?.lines.filter((line) => line.id !== ROOT_BRANCH_ID || directory.defaultBranchId !== ROOT_BRANCH_ID) ?? []
      const visibleIds = new Set(lines.filter((line) => (!runningOnly || line.state.kind === "working")
        && (matchParent || includes(sidebarLineName(line, names) || line.id))).map((line) => line.id))
      for (const line of [...lines].reverse()) {
        if (line.parentId !== null && visibleIds.has(line.id)) visibleIds.add(line.parentId)
      }
      const branches = lines.filter(({ id }) => visibleIds.has(id) && !hiddenBranches.some((entry) =>
        entry.sessionId === session.sessionId && entry.branchId === id))
      return branches.length > 0 || (matchParent && (!runningOnly || session.running))
        ? [{ session, directory, branches }] : []
    })
    return rows.length ? [{ workspace, rows }] : []
  }).sort((left, right) => bySort(left.rows[0]!.session, right.rows[0]!.session))

  function moveFocus(event: KeyboardEvent) {
    if (event.nativeEvent.isComposing || event.altKey || event.ctrlKey || event.metaKey || event.shiftKey) return
    if (event.key !== "ArrowDown" && event.key !== "ArrowUp") return
    const searching = event.target === searchField.current
    if (searching && event.key === "ArrowUp") return
    const rows = [...list.current!.querySelectorAll<HTMLButtonElement>(".rw-directory-session:enabled")]
      .filter(row => !row.closest("[hidden], [inert]"))
    const index = rows.indexOf(event.target as HTMLButtonElement)
    if (!searching && index < 0) return
    event.preventDefault()
    if (index === 0 && event.key === "ArrowUp") searchField.current?.focus()
    else rows[index + (event.key === "ArrowDown" ? 1 : -1)]?.focus()
  }

  return <>
    <div className="rw-directory-controls">
      <SearchField className="rw-directory-search" aria-label={translate("sidebar.searchPlaceholder")} value={query} onChange={setQuery}>
        <SearchField.Group>
          <SearchField.SearchIcon />
          <SearchField.Input ref={searchField} placeholder={translate("sidebar.searchPlaceholder")} onKeyDown={moveFocus} />
          <SearchField.ClearButton />
        </SearchField.Group>
      </SearchField>
      <Popover>
        <Button className="rw-sidebar-icon" variant="tertiary" isIconOnly aria-label={translate("sidebar.sortFilters")}><ArrowDownUp size={15} aria-hidden="true" /></Button>
        <Popover.Content placement="bottom end" className="rw-directory-filter">
          <Popover.Dialog aria-label={translate("sidebar.sortFilters")}>
            <RadioGroup value={sort} onChange={(value) => {
              if (value === "recentActive" || value === "recentCreated") ui.sidebarSortBy = value
            }}>
              <Label>{translate("sidebar.sort")}</Label>
              {(["recentActive", "recentCreated"] as const).map(value => <Radio key={value} value={value}>
                <Radio.Content>
                  <Radio.Control><Radio.Indicator /></Radio.Control>
                  <Label>{translate(`sidebar.${value}`)}</Label>
                </Radio.Content>
              </Radio>)}
            </RadioGroup>
            <Checkbox isSelected={runningOnly} onChange={setRunningOnly}>
              <Checkbox.Content>
                <Checkbox.Control><Checkbox.Indicator /></Checkbox.Control>
                <Label>{translate("sidebar.runningOnly")}</Label>
              </Checkbox.Content>
            </Checkbox>
          </Popover.Dialog>
        </Popover.Content>
      </Popover>
    </div>
    {runningOnly && <Button className="rw-running-filter" variant="ghost" size="sm" aria-label={translate("sidebar.clearRunningFilter")} onPress={() => {
      setRunningOnly(false); searchField.current?.focus()
    }}><Chip color="accent"><span className="rw-live" aria-hidden="true" /><Chip.Label>{translate("sidebar.runningOnly")}</Chip.Label><X size={13} aria-hidden="true" /></Chip></Button>}
    <ScrollShadow ref={list} role="navigation" size={16} className="rw-workspaces" aria-label={translate("sidebar.workspaces")} onKeyDown={moveFocus}>
      {phase !== "connected" && <p className="rw-muted" role="status">{translate(phase === "reconnecting" ? "connection.reconnecting" : "connection.connecting")}</p>}
      {error && <p className="rw-error" role="alert">{error}</p>}
      {loaded && visible.length === 0 && <p className="rw-directory-empty">{translate(search || runningOnly ? "sidebar.noMatches" : "sidebar.noWorkspaces")}</p>}
      {visible.map(({ workspace, rows }) => <SessionGroup key={workspace.cwd} workspace={workspace} rows={rows} active={active}
        filtered={search !== "" || runningOnly} phase={phase} activeSurface={activeSurface} {...branchProps}
        select={select} newSession={newSession} archiveSession={archiveSession} />)}
    </ScrollShadow>
    <footer className="rw-directory-footer">
      <Button variant="ghost" size="sm" className="rw-sidebar-action" onPress={openArchive}>
        <Archive size={15} aria-hidden="true" /> {translate("sidebar.archived")}
      </Button>
      <Button variant="ghost" size="sm" className="rw-sidebar-action" onPress={openSettings}>
        <Settings size={15} aria-hidden="true" /> {settingsLabel}
      </Button>
    </footer>
  </>
}

const initialRows = 5
const additionalRows = 20

function SessionGroup({ workspace, rows, active, filtered, phase, activeSurface, collapsedSessions, toggleSession, loadBranches, loadForkMarker, loadBranchName, activeBranch, openBranch, archiveBranch, forkedSessions, branchErrors, branchNames, select, newSession, archiveSession }: DirectoryBranches & {
  workspace: Workspace
  rows: DirectoryRow[]
  active: string | undefined
  filtered: boolean
  phase: ConnectionPhase
  activeSurface: boolean
  select: (id: string) => void
  newSession: (cwd: string) => void
  archiveSession: (id: string) => void
}) {
  const expanded = useStoreValue(useCallback(() => ui.isWorkspaceExpanded(workspace.cwd), [workspace.cwd]))
  const [limit, setLimit] = useState(initialRows)
  const listId = useId()
  const open = filtered || expanded
  const visible = filtered ? rows : rows.slice(0, limit)
  const hasMore = visible.length < rows.length
  const activeWork = !open && rows.some(({ session, branches }) => session.running || branches.some((line) => line.state.kind === "working"))
  const fetchSignature = activeSurface && open && phase === "connected"
    ? visible.map(({ session: { sessionId }, directory, branches }) => {
      const missingBranches = directory === undefined && !branchErrors.has(sessionId) ? "b" : ""
      const checkFork = directory !== undefined ? "f" : ""
      const fetched = branchNames.get(sessionId)
      const missingNames = filtered || !collapsedSessions.has(sessionId)
        ? branches.filter((line) => needsBranchName(line, fetched)).map(({ id }) => id).join(",")
        : ""
      return `${sessionId}:${missingBranches}${checkFork}:${missingNames}`
    }).join("|")
    : ""
  const latestVisible = useRef(visible)
  latestVisible.current = visible
  const latestBranchNames = useRef(branchNames)
  latestBranchNames.current = branchNames
  useEffect(() => {
    if (!fetchSignature) return
    for (const { session: { sessionId }, directory, branches } of latestVisible.current) {
      if (directory === undefined && !branchErrors.has(sessionId)) loadBranches(sessionId)
      if (directory !== undefined) loadForkMarker(sessionId)
      if (filtered || !collapsedSessions.has(sessionId)) {
        const fetched = latestBranchNames.current.get(sessionId)
        for (const line of branches) {
          if (needsBranchName(line, fetched)) loadBranchName(sessionId, line.id)
        }
      }
    }
  }, [fetchSignature, branchErrors, loadBranches, loadForkMarker, filtered, collapsedSessions, loadBranchName])
  return <Disclosure className="rw-directory-group" aria-label={workspace.name} isExpanded={open}
    onExpandedChange={() => { if (!filtered) ui.toggleWorkspace(workspace.cwd) }}>
    <div className="rw-group-heading">
      <Disclosure.Trigger className="rw-group-toggle" isDisabled={filtered}>
        <ChevronRight className="rw-group-chevron" size={14} aria-hidden="true" />
        <Folder size={14} aria-hidden="true" />
        <span title={workspace.cwd}>{workspace.name}</span>
        {activeWork && <span className="rw-live" role="img" aria-label="Running session" />}
      </Disclosure.Trigger>
      {!open && <Button variant="ghost" size="sm" className="rw-group-count" aria-label={`Expand ${workspace.name}, ${rows.length} ${rows.length === 1 ? "session" : "sessions"}`}
        aria-controls={listId} aria-expanded={false} onPress={() => ui.toggleWorkspace(workspace.cwd)}>{rows.length}</Button>}
      <Button variant="ghost" isIconOnly className="rw-sidebar-icon" aria-label={translate("sidebar.newInWorkspace", { name: workspace.name })}
        onPress={() => newSession(workspace.cwd)}><Plus size={15} aria-hidden="true" /></Button>
    </div>
    <Disclosure.Content className="rw-session-clip" inert={!open}>
      <ul id={listId}>
        {visible.map(({ session, directory, branches }) => {
          const title = titleFor(session)
          const sessionId = session.sessionId
          const forkLabel = forkedSessions.has(sessionId) ? translate("sidebar.forkedSession") : undefined
          const childrenOpen = filtered || !collapsedSessions.has(sessionId)
          const hasChildren = branches.length > 0
          const discoveryError = directory === undefined ? branchErrors.get(sessionId) : undefined
          const actionsLabel = translate("sidebar.sessionActions", { name: title })
          return <li key={session.sessionId}>
            <div className="rw-directory-row-main">
              <Button className="rw-directory-session" variant="ghost" size="sm" aria-label={title} aria-description={[forkLabel, session.running ? "Running" : undefined].filter(Boolean).join(" · ") || undefined}
                aria-current={active === sessionId && activeBranch === undefined ? "page" : undefined} onPress={() => select(sessionId)}>
                {forkLabel && <span className="rw-session-fork" title={forkLabel} aria-hidden="true"><GitFork size={14} /></span>}
                <span className="rw-session-copy">{title}</span>
                {session.running && <span className="rw-live" aria-hidden="true" />}
              </Button>
              <div className="rw-directory-row-actions">
                {hasChildren && !filtered && <Button variant="ghost" isIconOnly className="rw-sidebar-icon rw-member-toggle"
                  aria-label={translate(childrenOpen ? "sidebar.hideChildren" : "sidebar.showChildren", { name: title })} aria-expanded={childrenOpen}
                  aria-controls={`${listId}-children-${sessionId}`} onPress={() => toggleSession(sessionId)}>
                  <ChevronRight size={14} aria-hidden="true" />
                </Button>}
                {!session.running && <Dropdown>
                  <Dropdown.Trigger className="rw-sidebar-icon rw-row-menu" aria-label={actionsLabel}>
                    <Ellipsis size={15} aria-hidden="true" />
                  </Dropdown.Trigger>
                  <Dropdown.Popover placement="bottom end">
                    <Dropdown.Menu aria-label={actionsLabel}>
                      <Dropdown.Item onAction={() => archiveSession(sessionId)}>{translate("sidebar.archive")}</Dropdown.Item>
                    </Dropdown.Menu>
                  </Dropdown.Popover>
                </Dropdown>}
              </div>
            </div>
            {(hasChildren || discoveryError) && <ul className="rw-member-list" id={`${listId}-children-${sessionId}`} hidden={!childrenOpen}>
              {directory && branches.map((line) => {
                const isRoot = line.id === ROOT_BRANCH_ID
                const name = isRoot ? translate("lines.rootBranch") : sidebarLineName(line, branchNames.get(sessionId)) || translate("lines.untitledBranch")
                const running = line.state.kind === "working"
                return <li key={line.id} className="rw-branch-row" style={{ marginInlineStart: `${Math.max(0, Math.min(line.depth - 1, 3)) * .65}rem` }}>
                  <Button variant="ghost" size="sm" className="rw-directory-session rw-directory-member" aria-label={name} aria-description={running ? "Running" : undefined}
                    aria-current={active === sessionId && activeBranch === line.id ? "page" : undefined}
                    isDisabled={line.state.kind === "creation-failed"} onPress={() => openBranch(sessionId, line.id)}>
                    <span className="rw-session-copy">{name}</span>
                    <span className={running ? "rw-live rw-branch-breathing" : "rw-live invisible"} aria-hidden="true" />
                  </Button>
                  {!isRoot && <Dropdown>
                    <Dropdown.Trigger className="rw-sidebar-icon rw-row-menu" aria-label={translate("sidebar.sessionActions", { name })}>
                      <Ellipsis size={15} aria-hidden="true" />
                    </Dropdown.Trigger>
                    <Dropdown.Popover placement="bottom end">
                      <Dropdown.Menu aria-label={translate("sidebar.sessionActions", { name })}>
                        <Dropdown.Item onAction={() => archiveBranch(sessionId, line.id, name)}>{translate("sidebar.archive")}</Dropdown.Item>
                      </Dropdown.Menu>
                    </Dropdown.Popover>
                  </Dropdown>}
                </li>
              })}
              {discoveryError && <li className="rw-branch-discovery">
                <small role="alert">{discoveryError}</small><Button variant="ghost" size="sm" isDisabled={phase !== "connected"} onPress={() => loadBranches(sessionId)}>Retry</Button>
              </li>}
            </ul>}
          </li>
        })}
        {!filtered && rows.length > initialRows && <li>
          <Button variant="ghost" size="sm" className="rw-sidebar-action rw-directory-more"
            onPress={() => setLimit(hasMore ? limit + additionalRows : initialRows)}>{translate(hasMore ? "sidebar.showMore" : "sidebar.showLess")}</Button>
        </li>}
      </ul>
    </Disclosure.Content>
  </Disclosure>
}
