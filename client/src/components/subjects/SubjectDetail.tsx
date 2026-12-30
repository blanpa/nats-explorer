import { useCallback, useEffect, useRef, useState } from 'react';
import * as DropdownMenu from '@radix-ui/react-dropdown-menu';
import type { NatsMessage } from 'shared';
import {
  Bell,
  Check,
  Copy,
  Crosshair,
  Route,
  Diff,
  Eraser,
  FolderTree,
  History,
  LineChart,
  MoreVertical,
  MousePointerClick,
  Pin,
  Send,
  Timer,
  X,
} from 'lucide-react';
import { api, errorMessage } from '../../lib/api';
import { useCanWrite, useRunsServer } from '../../lib/auth';
import { clearSubject, loadOlder, loadOlderBranch } from '../../lib/feed';
import { byArrival, newerFirst, recentRate } from '../../lib/messages';
import { useAsync } from '../../lib/useAsync';
import { copyToClipboard, extractNumber, formatBytes, formatCount, formatTime, prettyJson, readSetting, writeSetting } from '../../lib/utils';
import { HISTORY_RAIL_WIDTH, MAX_LOADED_MESSAGES, useBranchMessages, useLiveView, useStore, useSubjectMessages } from '../../store';
import { Button, IconButton } from '../ui/Button';
import { confirm } from '../ui/Dialog';
import { Badge, EmptyState, HeaderDivider, menuClass, menuItemClass as itemClass, PaneHeader, Since } from '../ui/misc';
import { toast } from '../ui/Toast';
import DiffView from './DiffView';
import ExportMenu from './ExportMenu';
import { EXPORT_MAX_MESSAGES, fetchWholeRange } from '../../lib/exportRange';
import { HistorySearchInput, SearchSummary, useHistorySearch } from './HistorySearch';
import RangePicker from './RangePicker';
import { windowRange } from '../../lib/timeRange';
import HistoryRail from './HistoryRail';
import { ResizeHandle } from '../layout/ResizeHandle';
import MessageList from './MessageList';
import MessagePanel from './MessagePanel';
import MultiSubjectView from './MultiSubjectView';
import { findBookmark, useBookmarks } from '../../lib/bookmarks';
import BookmarkButton from './BookmarkButton';
import HeaderList from './HeaderList';
import MatchDialog from './MatchDialog';
import TraceDialog from './TraceDialog';
import StepLatencyDialog from './StepLatencyDialog';
import { msgId, repeatedIds } from '../../lib/natsHeaders';
import { isDelayField } from '../../lib/payloadTime';
import RuleDialog from '../alerts/RuleDialog';
import { alertRuleForSubject } from '../../lib/alerts';
import type { AlertRule } from 'shared';
import PayloadViewer from './PayloadViewer';
import { messageForPoint, windowFor } from './pickMessage';
import PublishDrawer from './PublishDrawer';
import SchemaPanel from './SchemaPanel';
import TrendStrip from './TrendStrip';
import ChartPanel, { type ChartSettings, persistChartSettings, savedAgg, savedLayout, savedNormalize, savedChartType } from './ChartPanel';

/** Messages per request, for the first page of a range and every one after. */
const RANGE_PAGE = 2000;
/**
 * How far a range fills itself in before it waits to be scrolled. It is
 * higher than the live view's ceiling because a range does not grow: the
 * messages are read once and then sit there, where a live subject keeps
 * arriving and every message is held with its payload.
 */
const RANGE_AUTOLOAD_MAX = 50_000;

/** How many fields one chart panel takes. Past six the colours repeat and the legend stops being readable. */
const MAX_CHART_FIELDS = 6;

export default function SubjectDetail() {
  const count = useStore(s => s.selectedSubjects.length);
  if (count > 1) return <MultiSubjectView />;
  return <SingleSubjectView />;
}

function SingleSubjectView() {
  const subject = useStore(s => s.selectedSubject);
  const messages = useSubjectMessages(subject);
  const branchMessages = useBranchMessages(subject);
  const view = useLiveView(subject);
  const selectedMessage = useStore(s => s.selectedMessage);
  const setSelectedMessage = useStore(s => s.setSelectedMessage);
  // Jumps from a list or a panel open the branches above the subject.
  const revealSubject = useStore(s => s.revealSubject);
  const connections = useStore(s => s.connections);
  const prefillPublish = useStore(s => s.prefillPublish);
  const historyDb = useStore(s => s.historyDb);
  const railWidth = useStore(s => s.historyRailWidth);
  const setRailWidth = useStore(s => s.setHistoryRailWidth);

  const [showHistory, setShowHistoryState] = useState(() => readSetting('ne.historyRail', true));
  const setShowHistory = (v: boolean) => {
    writeSetting('ne.historyRail', v);
    setShowHistoryState(v);
  };
  const [showDiff, setShowDiff] = useState(false);
  // Several fields can be charted at once. The order is the order they were
  // added, which is also the order the colours are handed out in.
  const [chartFields, setChartFields] = useState<string[]>([]);
  const [chartSettings, setChartSettingsState] = useState<ChartSettings>(() => ({
    type: savedChartType(),
    layout: savedLayout(),
    agg: savedAgg(),
    normalize: savedNormalize(),
  }));
  const setChartSettings = (patch: Partial<ChartSettings>) =>
    setChartSettingsState(prev => {
      const next = { ...prev, ...patch };
      persistChartSettings(next);
      return next;
    });
  const toggleChartField = (f: string) => setChartFields(fs => (fs.includes(f) ? fs.filter(x => x !== f) : [...fs, f].slice(-MAX_CHART_FIELDS)));
  const [copied, setCopied] = useState(false);
  // The range lives in the store, so a link can name it and the subject
  // selection clears it. Switching the persistent history off takes the
  // range with it: without a database there is nothing behind it and the
  // view would stay empty.
  const rangeState = useStore(s => s.range);
  const setRange = useStore(s => s.setRange);
  const range = historyDb ? rangeState : null;
  // A row of the search results or the branch list, shown under it.
  const [listMessage, setListMessage] = useState<NatsMessage | null>(null);
  const search = useHistorySearch(subject, range);
  const bookmarks = useBookmarks(s => s.items);
  const canWrite = useCanWrite();
  const canEditRules = useRunsServer();
  // Messages of the chosen time range from the persistent history.
  const ranged = useAsync(
    () => (subject && range ? api.getHistoryRange(subject, { from: range.from, to: range.to, branch: true, limit: RANGE_PAGE, count: true }) : null),
    [subject, range?.from, range?.to],
    { key: subject && range ? `range:${subject}:${range.from}:${range.to}` : undefined },
  );
  const [loadingOlderRange, setLoadingOlderRange] = useState(false);
  // How far an export has got while it pages the range in.
  const [exportProgress, setExportProgress] = useState<number | null>(null);
  // A rule being written for this subject, from the subject rather than
  // from the Alerts module: the pattern is the thing on screen, and typing
  // it out again is where a subject like uns.acme.factory-berlin.assembly
  // gets a token wrong.
  const [alertDraft, setAlertDraft] = useState<AlertRule | null>(null);
  // "Who would receive this?" for the subject on screen.
  const [matching, setMatching] = useState<string | null>(null);
  // The message on screen, followed through the other subjects it touched.
  const [tracing, setTracing] = useState<NatsMessage | null>(null);
  // A message held as the one to compare against. "Diff to previous"
  // answers "what changed just now"; the question after an incident is
  // "what changed since it was still working", and that message is rarely
  // the one before.
  const [reference, setReference] = useState<NatsMessage | null>(null);
  const [stepping, setStepping] = useState<string | null>(null);
  const { data: rangedData, setData: setRangedData } = ranged;

  // Pages backwards through the range, the same way the live history does:
  // every connection that contributed keeps its own (timestamp, sequence)
  // cursor, so messages sharing a millisecond are not skipped.
  const loadOlderRange = useCallback(async () => {
    if (!subject || !range || !rangedData?.more || loadingOlderRange) return;
    if (rangedData.messages.length >= RANGE_AUTOLOAD_MAX) return;
    const cursors = new Map<string, NatsMessage>();
    // Newest first, so the last message of a connection is its oldest.
    for (const m of rangedData.messages) if (m.connId) cursors.set(m.connId, m);
    if (cursors.size === 0) return;
    setLoadingOlderRange(true);
    try {
      const pages = await Promise.all(
        [...cursors].map(([connId, m]) =>
          api.getHistoryRange(subject, {
            from: range.from,
            to: range.to,
            branch: true,
            limit: RANGE_PAGE,
            connId,
            beforeTs: m.timestamp,
            beforeSeq: m.sequence,
          }),
        ),
      );
      const older = pages.flatMap(p => p.messages);
      // A page that brings nothing while the server still says "more" would
      // make the loop below spin forever; the empty page is the end.
      const more = older.length > 0 && pages.some(p => p.more);
      setRangedData(prev => (prev ? { ...prev, messages: prev.messages.concat(older), more } : prev));
    } catch (err) {
      toast.error('Older messages not loaded', errorMessage(err));
    } finally {
      setLoadingOlderRange(false);
    }
  }, [subject, range, rangedData, loadingOlderRange, setRangedData]);

  // Picking a range means asking for that range, not for its first page. It
  // fills itself in from here on: the count above it is the real one from
  // the start, and scrolling is for reading rather than for loading.
  useEffect(() => {
    if (range && rangedData?.more && !loadingOlderRange && rangedData.messages.length < RANGE_AUTOLOAD_MAX) loadOlderRange();
  }, [range, rangedData, loadingOlderRange, loadOlderRange]);

  // Reset per-subject UI state when the subject changes.
  // biome-ignore lint/correctness/useExhaustiveDependencies: the reset belongs to a subject change, which the body itself does not read
  useEffect(() => {
    setChartFields([]);
    setShowDiff(false);
    setListMessage(null);
  }, [subject]);

  /**
   * A drag across a chart chooses the time range. It is the same range the
   * picker sets, so the chart, the history below it and the export all move
   * together -- and the server reduces over the shorter window, which is why
   * zooming in shows detail that was not on screen before. Without a
   * database there is no range to set, so there is nothing to drag either.
   */
  const zoomToWindow = historyDb ? (from: number, to: number) => setRange(windowRange(from, to)) : undefined;

  // The chart's history comes reduced from the server and is refreshed now
  // and then; live messages fill the gap in between. One request per field,
  // in parallel: they are independent and the answers are small.
  const fieldKey = chartFields.join(',');
  const { data: seriesByField } = useAsync(
    async () => {
      if (!subject || chartFields.length === 0) return {};
      const answers = await Promise.all(
        // A delay is two clocks subtracted, not a field's value: the server
        // has no series for it, and the browser computes it from the
        // messages it holds.
        chartFields.map(f =>
          isDelayField(f) ? null : api.getSeries(subject, f, { points: 600, from: range?.from, to: range?.to, agg: chartSettings.agg }).catch(() => null),
        ),
      );
      return Object.fromEntries(chartFields.map((f, i) => [f, answers[i]]));
    },
    [subject, fieldKey, range?.from, range?.to, chartSettings.agg],
    {
      interval: range ? undefined : 15_000,
      key: subject && fieldKey ? `series:${subject}:${fieldKey}:${chartSettings.agg}:${range?.from ?? 'live'}` : undefined,
    },
  );

  // Which message the scroll is holding, so only that one is let go again;
  // up here with the other hooks, because the return below is an early one.
  const autoHeld = useRef<NatsMessage | null>(null);

  if (!subject) {
    return <EmptyState icon={MousePointerClick} title="Select a subject" description="Ctrl-click watches several subjects at once." />;
  }

  // A time range is the same view with other data: the messages come from
  // the database instead of the live feed, oldest first as everywhere else.
  const rangedAll = ranged.data?.messages ?? [];
  const rangedOwn = range ? [...rangedAll].filter(m => m.subject === subject).sort(byArrival) : [];
  const rangedBelow = range ? [...rangedAll].filter(m => m.subject !== subject).sort(newerFirst) : [];
  const shownMessages = range ? rangedOwn : messages;
  const shownBelow = range ? rangedBelow : branchMessages;

  const latest = shownMessages[shownMessages.length - 1];
  const pinned = selectedMessage && selectedMessage.subject === subject ? selectedMessage : null;
  const display = pinned ?? latest;
  const displayIndex = display ? shownMessages.lastIndexOf(display) : -1;
  const previous = displayIndex > 0 ? shownMessages[displayIndex - 1] : null;
  const rate = recentRate(messages);
  // A deduplication id that occurs twice among the messages on screen is
  // either a duplicate window that has passed, or an id that is not unique.
  const repeatedMsgIds = repeatedIds(shownMessages);
  const displayMsgId = msgId(display?.headers);

  /**
   * Reading back means looking at what happened, not at what is happening.
   * So scrolling away from the newest messages holds the one on screen
   * instead of letting every arrival replace it: reading the payload of
   * something from ten minutes ago while the viewer jumps to the newest
   * twice a second is not reading it. Scrolling back to the top follows
   * again, and so does the badge that says it is held.
   *
   * The signal is the scroll and not the page of older messages, because a
   * short list is at its end the moment it is drawn: paging in what follows
   * would have frozen the view of every quiet subject before anyone had
   * looked at it.
   */
  const holdWhileReadingBack = (away: boolean) => {
    if (range) return;
    if (away) {
      if (!pinned && latest) {
        autoHeld.current = latest;
        setSelectedMessage(latest);
      }
    } else if (autoHeld.current && selectedMessage === autoHeld.current) {
      // Only what the scroll held is released by it; a message the reader
      // picked stays picked.
      autoHeld.current = null;
      setSelectedMessage(null);
    }
  };
  // A selected branch (no messages of its own) shows what flows below it.
  const isBranch = shownMessages.length === 0 && shownBelow.length > 0;
  const connOf = (id?: string) => connections.find(c => c.id === id);

  // Forgetting one subject, or a branch with everything under it. The rest
  // of the recorded history stays.
  const clearThis = async () => {
    const branch = isBranch || shownBelow.length > 0;
    const ok = await confirm({
      title: branch ? `Clear the history below ${subject}?` : `Clear the history of ${subject}?`,
      message: branch
        ? 'The recorded messages of this subject and everything below it are forgotten, in memory and on disk. New messages are recorded again.'
        : 'The recorded messages of this subject are forgotten, in memory and on disk. New messages are recorded again.',
      confirmLabel: 'Clear',
      danger: true,
    });
    if (!ok) return;
    try {
      const cleared = await clearSubject(subject, branch);
      toast.success('History cleared', `${cleared} subject${cleared === 1 ? '' : 's'} forgotten.`);
    } catch (err) {
      toast.error('Could not clear the history', errorMessage(err));
    }
  };

  const copySubject = async () => {
    if (await copyToClipboard(subject)) {
      setCopied(true);
      setTimeout(() => setCopied(false), 1200);
    }
  };

  // Clicking a chart point pins the message behind it. The value decides,
  // not only the time: a downsampled or aggregated point covers several
  // messages, and the interesting one is the one that produced the peak.
  const pickPoint = async (point: { t: number; v: number }, field: string) => {
    const win = windowFor(seriesByField?.[field]?.source);
    const local = messageForPoint(shownMessages, field, point, win);
    if (local) {
      setSelectedMessage(local);
      return;
    }
    if (!useStore.getState().historyDb) {
      toast.info('Message no longer here', 'This point is older than what the browser holds. Switching the persistent history on keeps it.');
      return;
    }
    try {
      const res = await api.getHistoryRange(subject, { from: point.t - win, to: point.t + win, limit: 500 });
      const found = messageForPoint(res.messages, field, point, win);
      if (found) setSelectedMessage(found);
      else toast.info('No message found', 'Nothing recorded around that point carries the field.');
    } catch (err) {
      toast.error('Could not load the message', errorMessage(err));
    }
  };

  const rangeLoaded = rangedAll.length;
  // The count from the index, when the server was asked for one. A payload
  // filter leaves it out: only reading the messages can say how many it keeps.
  const rangeTotal = rangedData?.total ?? null;
  const rangeFilling = !!(range && (loadingOlderRange || rangedData?.more));

  // An export asks for what was selected, not for what has been scrolled
  // into view: with a range active it pages the rest in first. Live, the
  // view already holds everything the server keeps in memory for the
  // subject, so there is nothing to fetch.
  const loadAllForExport = range
    ? async () => {
        const { messages: all, truncated } = await fetchWholeRange(subject, range, { messages: rangedAll, more: rangedData?.more }, n => setExportProgress(n));
        setExportProgress(null);
        if (truncated) {
          toast.info('Export shortened', `${formatCount(EXPORT_MAX_MESSAGES)} messages is the most one export carries; older ones are not in the file.`);
        }
        const own = all.filter(m => m.subject === subject).sort(byArrival);
        const below = all.filter(m => m.subject !== subject).sort(newerFirst);
        return isBranch ? below : own;
      }
    : undefined;

  // Where the message on screen sits in the chart, so both directions match:
  // click a point to see its payload, and see the payload's point marked.
  const chartMarker = (() => {
    // Only with one field: with several the dot would sit on one line and
    // say nothing about the others.
    if (chartFields.length !== 1 || !display) return null;
    const v = extractNumber(display.payload, chartFields[0]);
    return v === null ? null : { t: display.timestamp, v };
  })();

  const segments = subject.split('.');
  // A bookmark note belongs next to the subject it describes.
  const note = findBookmark(bookmarks, subject)?.note;
  const header = (
    <PaneHeader className="h-auto py-2 items-start">
      <div className="min-w-0 flex-1">
        <div className="font-mono text-md text-fg break-all leading-snug">
          {segments.map((seg, i) => (
            <span key={`${i}-${seg}`}>
              <span className={i === segments.length - 1 ? 'font-semibold' : ''}>{seg}</span>
              {i < segments.length - 1 && <span className="text-faint mx-px">.</span>}
            </span>
          ))}
          {isBranch && <span className="text-faint">.&gt;</span>}
        </div>
        {note && <div className="text-xs text-muted mt-1 whitespace-pre-wrap break-words max-w-[70ch]">{note}</div>}
        <div className="flex flex-wrap items-center gap-x-3 gap-y-1 mt-1 text-xs text-muted">
          {isBranch ? (
            <span>
              {formatCount(shownBelow.length)} {range ? `below this subject in ${range.prose}` : 'recent messages below this subject'}
            </span>
          ) : (
            <>
              <span>
                {formatCount(shownMessages.length)} {range ? `in ${range.label}` : 'in history'}
              </span>
              {!range && rate > 0 && <span className="text-warn">{rate < 10 ? rate.toFixed(1) : Math.round(rate)} msg/s</span>}
              {/* When it last sent, and how long ago -- the figure that
                  says a subject has gone quiet, which the time alone does
                  not until you work it out. */}
              {latest && (
                <span>
                  last {formatTime(latest.timestamp)} · <Since ts={latest.timestamp} />
                </span>
              )}
              {latest && <span>{formatBytes(latest.size)}</span>}
            </>
          )}
          {/* Paging a long range in takes a moment; silence would read as a
              dead menu. */}
          {exportProgress !== null && <span className="text-accent">gathering {formatCount(exportProgress)} for the export…</span>}
        </div>
      </div>
      {/* Three groups, in the order the questions come: what is this
          subject, what is in it, what do I do with it. The one irreversible
          action is not among them -- it sits in the overflow, because a row
          where every other click is harmless is the wrong place to keep a
          button that deletes from disk. */}
      <div className="flex items-center gap-1 shrink-0">
        {subject && <BookmarkButton subject={subject} />}
        <IconButton label="Copy subject" onClick={copySubject}>
          {copied ? <Check size={14} className="text-ok" /> : <Copy size={14} />}
        </IconButton>
        <HeaderDivider />
        <HistorySearchInput search={search} />
        <ExportMenu
          messages={isBranch ? shownBelow : shownMessages}
          name={range ? `${subject}-${range.label}` : subject}
          subject={subject}
          loadAll={loadAllForExport}
          scope={range ? range.prose : undefined}
        />
        <HeaderDivider />
        <Button
          variant="outline"
          icon={<Send size={13} />}
          onClick={() => prefillPublish({ subject: isBranch ? `${subject}.` : subject, payload: display ? prettyJson(display.payload) : undefined })}
        >
          Publish here
        </Button>
        {/* Asking what matches a subject reads nothing and changes nothing,
            so it is there for a viewer too; the two below it are writes. */}
        <DropdownMenu.Root>
          <DropdownMenu.Trigger asChild>
            <IconButton label={`More for ${subject}`}>
              <MoreVertical size={14} />
            </IconButton>
          </DropdownMenu.Trigger>
          <DropdownMenu.Portal>
            <DropdownMenu.Content align="end" sideOffset={6} className={menuClass}>
              <DropdownMenu.Item className={itemClass} onSelect={() => setMatching(subject)}>
                <Crosshair size={13} /> What matches this subject?…
              </DropdownMenu.Item>
              {display && (
                <DropdownMenu.Item className={itemClass} onSelect={() => setTracing(display)}>
                  <Route size={13} /> Follow this message…
                </DropdownMenu.Item>
              )}
              <DropdownMenu.Item className={itemClass} onSelect={() => setStepping(subject)}>
                <Timer size={13} /> Time to another subject…
              </DropdownMenu.Item>
              {canWrite && (
                <>
                  {canEditRules && (
                    <DropdownMenu.Item className={itemClass} onSelect={() => setAlertDraft(alertRuleForSubject(subject, isBranch || shownBelow.length > 0))}>
                      <Bell size={13} /> {isBranch || shownBelow.length > 0 ? 'Alert on this branch…' : 'Alert on this subject…'}
                    </DropdownMenu.Item>
                  )}
                  <DropdownMenu.Separator className="h-px bg-line my-1" />
                  <DropdownMenu.Item className={`${itemClass} text-danger`} onSelect={clearThis}>
                    <Eraser size={13} /> {isBranch || shownBelow.length > 0 ? 'Clear history below…' : 'Clear history…'}
                  </DropdownMenu.Item>
                </>
              )}
            </DropdownMenu.Content>
          </DropdownMenu.Portal>
        </DropdownMenu.Root>
        {alertDraft && <RuleDialog rule={alertDraft} onClose={() => setAlertDraft(null)} />}
        {matching !== null && <MatchDialog subject={matching} onClose={() => setMatching(null)} />}
        {tracing && <TraceDialog message={tracing} onClose={() => setTracing(null)} />}
        {stepping && <StepLatencyDialog subject={stepping} onClose={() => setStepping(null)} />}
      </div>
    </PaneHeader>
  );

  const rangeBar = historyDb ? (
    <div className="shrink-0 px-3 py-1.5 border-b border-line flex items-center gap-3">
      <RangePicker range={range} onChange={setRange} />
      {range && (
        <span className="ml-auto text-xs text-muted">
          {ranged.loading && !ranged.data ? (
            'Loading…'
          ) : ranged.error ? (
            <span className="text-danger">{ranged.error}</span>
          ) : (
            <>
              {/* The total is the range's, not the loaded part's, so it does
                  not climb while the pages arrive. */}
              {rangeTotal !== null && rangeLoaded < rangeTotal
                ? `${formatCount(rangeLoaded)} of ${formatCount(rangeTotal)} loaded`
                : `${formatCount(rangeTotal ?? rangeLoaded)} messages, ${range.label}`}
              {rangeFilling && <span className="text-accent ml-1">·</span>}
            </>
          )}
        </span>
      )}
    </div>
  ) : null;

  // Search results replace the list or the payload while a query is active.
  if (search.results !== null) {
    return (
      <div className="flex flex-col h-full min-h-0">
        {header}
        <SearchSummary search={search} />
        <MessageList
          className="flex-1 min-h-0"
          messages={search.results}
          // Across all subjects the full subject is the point of the row.
          subjectPrefix={search.scoped ? subject : ''}
          onOpen={s => s !== subject && revealSubject(s)}
          onSelect={setListMessage}
          selected={listMessage}
          onLoadOlder={search.loadMore}
          loadingOlder={search.loadingMore}
          atOldest={!search.more}
        />
        {listMessage && (
          <MessagePanel
            message={listMessage}
            onClose={() => setListMessage(null)}
            onOpenSubject={listMessage.subject === subject ? undefined : revealSubject}
          />
        )}
        <PublishDrawer />
      </div>
    );
  }

  if (isBranch) {
    return (
      <div className="flex flex-col h-full min-h-0">
        {header}
        {rangeBar}
        <MessageList
          className="flex-1 min-h-0"
          messages={shownBelow}
          subjectPrefix={subject}
          onOpen={revealSubject}
          onSelect={setListMessage}
          selected={listMessage}
          // A time range brings its own messages; that list grows with the rail.
          onLoadOlder={range ? loadOlderRange : () => loadOlderBranch(subject)}
          loadingOlder={range ? loadingOlderRange : !!view?.loadingOlderBranch}
          atOldest={range ? !rangedData?.more : !!view?.branchAtOldest}
        />
        {listMessage && <MessagePanel message={listMessage} onClose={() => setListMessage(null)} onOpenSubject={revealSubject} />}
        <div className="shrink-0 px-4 py-2 text-xs text-faint flex items-center gap-1.5 border-t border-line">
          <FolderTree size={12} /> Showing {formatCount(shownBelow.length)} messages below <span className="font-mono">{subject}</span>
          {range ? ` in ${range.prose}` : ', newest first'}. Click a row to see the message, "Open subject" to go there.
        </div>
        <PublishDrawer />
      </div>
    );
  }

  return (
    <div className="flex flex-col h-full min-h-0">
      {header}
      {rangeBar}

      <div className="flex-1 min-h-0 flex">
        {/*
          One message is enough for the rail. It used to want two -- a list
          of one row says nothing the payload beside it does not -- but the
          rail is also the way back into what was recorded, and a subject
          that has sent one message since this tab opened may have thousands
          on disk. Hiding it hid the way to them.
        */}
        {showHistory && shownMessages.length > 0 && (
          <>
            <HistoryRail
              messages={shownMessages}
              active={display}
              width={railWidth}
              onPick={m => setSelectedMessage(m === latest ? null : m)}
              onLoadOlder={range ? loadOlderRange : () => loadOlder(subject)}
              loadingOlder={range ? loadingOlderRange : !!view?.loadingOlder}
              atOldest={range ? !rangedData?.more : !!view?.atOldest}
              atCap={!range && messages.length >= MAX_LOADED_MESSAGES}
              onScrolledAway={holdWhileReadingBack}
            />
            <ResizeHandle
              label="history"
              width={railWidth}
              onChange={setRailWidth}
              min={HISTORY_RAIL_WIDTH[0]}
              max={HISTORY_RAIL_WIDTH[1]}
              reset={HISTORY_RAIL_WIDTH[2]}
            />
          </>
        )}

        <div className="flex-1 min-w-0 min-h-0 overflow-auto p-4 flex flex-col gap-4">
          {!display ? (
            (range ? ranged.loading : view?.loading) ? (
              <EmptyState compact title="Loading history…" />
            ) : (range ? ranged.error : view?.error) ? (
              <EmptyState compact title="History unavailable" description={(range ? ranged.error : view?.error) ?? undefined} />
            ) : range ? (
              <EmptyState compact title="Nothing recorded in this range" description={`No message on this subject in ${range.prose}.`} />
            ) : (
              <EmptyState compact title="Waiting for a message on this subject" />
            )
          ) : (
            <>
              <div className="flex flex-wrap items-center gap-2">
                <Button size="sm" variant="outline" active={showHistory} icon={<History size={13} />} onClick={() => setShowHistory(!showHistory)}>
                  History
                </Button>
                <Button
                  size="sm"
                  variant="outline"
                  active={showDiff}
                  disabled={!(reference ?? previous)}
                  icon={<Diff size={13} />}
                  onClick={() => setShowDiff(v => !v)}
                >
                  {reference ? 'Diff to reference' : 'Diff to previous'}
                </Button>
                <Button
                  size="sm"
                  variant="ghost"
                  icon={<Pin size={13} />}
                  title={
                    reference
                      ? `Comparing against the message from ${formatTime(reference.timestamp)}. Click to compare against the previous message again.`
                      : 'Hold this message as the one to compare every other against — the last good one, usually.'
                  }
                  onClick={() => setReference(r => (r ? null : display))}
                >
                  {reference ? `Reference · ${formatTime(reference.timestamp)}` : 'Compare to this'}
                </Button>
                {chartFields.length > 0 && (
                  <Button size="sm" variant="outline" active icon={<LineChart size={13} />} onClick={() => setChartFields([])}>
                    {chartFields.length === 1 ? (
                      <>
                        Chart: <span className="font-mono">{chartFields[0]}</span>
                      </>
                    ) : (
                      <>Charting {chartFields.length} fields</>
                    )}{' '}
                    <X size={12} />
                  </Button>
                )}
                {pinned && (
                  <Badge tone="info" className="cursor-pointer" title="Showing an older message. Click to follow the latest again.">
                    <span onClick={() => setSelectedMessage(null)}>pinned · {formatTime(pinned.timestamp)} · back to live</span>
                  </Badge>
                )}
                <div className="ml-auto flex items-center gap-2 text-xs text-muted">
                  {display.payloadType === 'json' && chartFields.length === 0 && <span className="hidden lg:inline">Click a number to chart it</span>}
                  {display.payloadType === 'json' && chartFields.length > 0 && chartFields.length < MAX_CHART_FIELDS && (
                    <span className="hidden lg:inline">Click another number to add it</span>
                  )}
                  <Badge tone="neutral">{display.payloadType}</Badge>
                </div>
              </div>

              <ChartPanel
                fields={chartFields}
                messages={shownMessages}
                seriesByField={seriesByField ?? {}}
                settings={chartSettings}
                onSettings={setChartSettings}
                onRemove={f => setChartFields(fs => fs.filter(x => x !== f))}
                onClear={() => setChartFields([])}
                onPick={pickPoint}
                marker={chartMarker}
                onZoom={zoomToWindow}
              />

              <TrendStrip messages={shownMessages} latest={display} selected={chartFields} onSelect={toggleChartField} />

              <PayloadViewer
                payload={display.payload}
                type={display.payloadType}
                subject={display.subject}
                size={display.size}
                onFieldSelect={toggleChartField}
                selectedFields={chartFields}
                maxHeight={showDiff ? 320 : undefined}
                className="shrink-0"
              />

              {subject && <SchemaPanel subject={subject} range={range} />}

              {showDiff && (reference ?? previous) && (
                <div>
                  <div className="section-title mb-1">Diff · {reference ? `reference ${formatTime(reference.timestamp)}` : 'previous'} → current</div>
                  <DiffView prev={prettyJson((reference ?? previous)!.payload)} curr={prettyJson(display.payload)} />
                </div>
              )}

              {display.headers && Object.keys(display.headers).length > 0 && (
                <div>
                  <div className="section-title mb-1">Headers</div>
                  <HeaderList headers={display.headers} repeated={!!displayMsgId && repeatedMsgIds.has(displayMsgId)} />
                </div>
              )}

              <div className="text-xs text-faint flex flex-wrap gap-x-4 gap-y-1">
                <span>
                  received {new Date(display.timestamp).toLocaleString()}.{String(display.timestamp % 1000).padStart(3, '0')}
                </span>
                {display.reply && (
                  <span>
                    reply-to <span className="font-mono text-muted">{display.reply}</span>
                  </span>
                )}
                {display.connId && connections.filter(c => c.connected).length > 1 && (
                  <span className="flex items-center gap-1">
                    via <span className="status-dot" style={{ background: connOf(display.connId)?.color }} /> {connOf(display.connId)?.name}
                  </span>
                )}
              </div>
            </>
          )}
        </div>
      </div>

      <PublishDrawer />
    </div>
  );
}
