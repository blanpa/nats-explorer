---
layout: default
title: Features
nav_order: 3
---

# Features

<details open markdown="block">
  <summary class="text-delta">Contents</summary>
1. TOC
{:toc}
</details>

---

## Subject tree

- Numeric fields of the latest message as sparklines with the current value; the history rail is open by default
- The subject header says when the last message arrived and how long ago, which is what says a subject has gone quiet; the status bar says how long the connection has been up
- Keyboard: `/` focuses the filter of the current module, Escape clears it, `j`/`k` walk the subject tree, arrow keys expand and collapse; Ctrl-K opens the **command palette**, where the modules, the saved and open connections, the theme, the settings and a link to the view are a few letters away -- and, from the second letter on, the subjects, streams, Key-Value buckets and the keys in all of them, object stores and the objects in all of them of the active connection, each opening where it lives (`GET /api/search`). The system's own subjects (`$JS.API…`, `_INBOX…`) are left out unless the search starts with `$` or `_`
- The explorer and the history rail are dragged to width by the handle on their edge; a double-click resets, and both widths are remembered
- Watch several subjects at once: Ctrl/Cmd-click adds subjects to the selection; the detail pane then shows the latest value and rate of each and one list of everything arriving on any of them, newest first
- Subjects split by `.` into a virtualized tree with the message count and rate of each subject and each branch. A collapsed branch also says how many subjects with messages are under it
- The quote icon in the header puts the last payload next to each subject. It is off by default, and off it is not sent over the socket at all
- Filter with several words; system roots (`$JS`, `$KV`, `$SYS`, `_INBOX`, …) are hidden behind a toggle
- **Only the network's traffic.** What the explorer does itself is not counted or recorded, even under `>`: the replies it waits for, its calls into the JetStream API, a KV put, the chunks of an object upload, a service discovery, the deliveries of the consumers it reads a stream with, and the server's heartbeats and flow control to its inboxes. Each connection waits for answers under an inbox prefix of its own (`_INBOX.<id>.…`, which a permission on `_INBOX.>` still covers), and that is how they are told apart; the subscriptions' connection shares it with the API's. A message the explorer publishes or a request it sends to an ordinary subject is traffic like anyone's and stays, and so do the server's advisories
- Selecting a branch shows the recent messages of everything below it
- Large subject spaces cost what is on screen, not what the server sees: see [Performance](#performance)
- Two subscriptions that overlap -- `uns.>` next to `uns.acme.>` -- are marked "doubled": NATS delivers one copy per subscription, so every message below the narrower pattern arrives twice, the rates and counts double, and nothing else says why

<img src="{{ '/screenshots/palette-dark.png' | relative_url }}" alt="The command palette: modules, connections, subjects, streams and keys a few letters away" loading="lazy">

## State

<img src="{{ '/screenshots/state-dark.png' | relative_url }}" alt="The State module: the newest message of every sensor with its fields in columns and its age" loading="lazy">

A message list answers "what was sent". In front of a running plant the question is "what is it": the newest value of every sensor, setpoint and counter at once. The State module is that table -- one row per subject under a root, the scalar fields of its newest message as columns (the ones most rows carry, commonest first), and its age beside it.

The age is why the table exists: a value is only as good as the moment it arrived, so a minute is marked and ten minutes are marked louder, and the Age header sorts the oldest first -- what is dead in a plant of two thousand subjects is then the first row rather than a hunt through a tree. Where the payloads carry the producer's own clock, a **Clock** column shows the gap to their arrival, and a negative one is marked: a clock running ahead is a problem, not a fast network. Copy takes what is on screen as CSV.

## Following a message

<img src="{{ '/screenshots/trace-dark.png' | relative_url }}" alt="An order followed through orders.created, orders.paid and orders.shipped, with the gap between each" loading="lazy">

A request and its reply, an order and its shipment, a saga across five services: the messages belong together and live on different subjects, and what ties them is a value inside them. "Follow this message…" in the overflow menu offers the values that could be it, searches the recorded history for the chosen one across every subject, and lists the hits in time order with the gap between each.

The candidates come best first: the trace id of a W3C `traceparent` header where the producers propagate one -- the id rather than the whole header, because every message of a trace carries that id while the span id after it belongs to this message alone -- then the `Nats-Msg-Id`, then the fields whose name reads like an id, then other strings, because a guess is what that is.

The gap is the point: a chain that reads `+12 ms`, `+8 ms`, `+4.2 s` says where it waited. A row opens its subject. Only recorded messages can be followed, so a subject nobody was subscribed to has none.

## Time between two subjects

<img src="{{ '/screenshots/step-latency-dark.png' | relative_url }}" alt="The time from orders.created to orders.shipped: the pairs, how many never arrived, the percentiles and the histogram" loading="lazy">

A service's request/reply latency is measured everywhere; the hop between two published messages is measured nowhere, and it is the one the business asks about. "Time to another subject…" in the overflow menu of a subject names the second subject, offers the fields both sides carry (id-like first) and pairs the messages by that value: p50, p95, p99, the spread as a histogram and the twenty slowest with both timestamps.

The headline is not the median. It is how many of the first messages never produced a second one -- "36 pairs, 4 never arrived" says something no latency number can. A second message belongs to the newest first message before it, so an id reused a day later pairs with its own run; a message on the far subject with nothing before it is counted apart.

## What matches a subject

<img src="{{ '/screenshots/match-dark.png' | relative_url }}" alt="What matches one sensor subject: the subscription, the stream that stores it and the alert rules that watch it" loading="lazy">

The overflow menu of a subject asks the question a wildcard makes hard: what would one concrete message on it actually run into? The answer is one dialog -- the connection's subscriptions that cover it, the streams that store it and through which of their own patterns, the consumers that would see it and how many filter it out, the alert rules that watch it, and the pinned schema that judges it. The subject can be edited in place, so it answers for one that has never been sent.

`*` covers one token and `>` the rest; stream subjects overlap; a consumer filter one level too deep is invisible until nothing arrives. `GET /api/match?subject=` answers the JetStream half for scripts.

## Narrow windows

<img src="{{ '/screenshots/narrow-dark.png' | relative_url }}" alt="The explorer on a phone: the detail of a subject, with a way back to the list" width="390" loading="lazy">

Below 768 pixels -- a phone, a tablet at the line, a split screen -- the list and the detail take turns: choosing a subject, a stream or a bucket shows its detail, and "Back to the list" shows the list again. Headers put their buttons on a second line rather than pushing the name out, and the module rail scrolls.

## Links

The address bar says what is on screen: the module, the connection, the subject with its time range, the stream, the bucket and its key, the store, the service or the request template -- `#/subjects?conn=…&subject=plant.oven.temp&from=…&to=…`. Copy it, or click the link icon in the header, and whoever opens it sees the same view: the connection is switched to, a saved one that is closed is opened, the branches above the subject unfold and the window is set. A link to a connection this explorer does not know says so and applies the rest.

The hash is the browser's own history too, so the back button walks back through the subjects that were opened; a zoom or a connection switch refines the entry it is on rather than adding one. Nothing of it reaches the server, which is why it works under a `BASE_PATH` and in the desktop app alike.

## Bookmarks

The star in the subject header keeps a subject, with an optional name, group and note. Bookmarks appear as their own panel above the tree and select their subject even when it is filtered out or has not sent anything yet; the note shows under the subject header. Selecting a subject that way, or from an alert or a message list, opens the branches above it in the tree. They travel with the other settings, so with file storage they follow the user to another browser.

## Clearing the history

The eraser in the subject header forgets the recorded messages of that subject. On a branch it takes everything below it as well, and the confirmation says which of the two is about to happen. The rest of the recorded history stays. Both the memory and the persistent copy are cleared, so a time range does not bring the messages back, and the subject leaves the tree until it sends again. The eraser in the Subjects pane header clears everything at once, after a confirmation: every recorded message of every connection, in memory and on disk, and the subject tree with them. A tree row that says three thousand messages with nothing behind it says less than an empty tree; subjects come back as they send again.

## Payload filter

<img src="{{ '/screenshots/payload-filter-dark.png' | relative_url }}" alt="A payload filter: only the sensors whose latest reading is over 20 degrees stay in the tree" loading="lazy">

The filter icon next to the subject filter opens an expression field. The expression is written in [CEL](https://cel.dev/) and the server evaluates it against the last message of every subject, so only matching subjects stay in the tree, and the same expression narrows the message list, the history search, time ranges and chart series.

An expression sees `subject`, `payload` (the parsed JSON document, or the text for other payloads), `raw`, `kind`, `headers`, `size`, `timestamp` and `reply`, plus the CEL string and math functions.

```
payload.temp > 80
has(payload.alarm) && payload.alarm.code in [3, 4]
subject.endsWith(".temp") && payload.unit == "C"
raw.contains("error") || size > 100000
payload.tags.exists(t, t == "hot")
```

A message that does not have the field simply does not match; a broken expression is reported instead of showing an empty tree. Expressions are compiled once and cached, and they only run over what a tab looks at, so a filter costs nothing on subjects nobody watches.

## Search

The search field over the recorded history looks at a subject and everything below it, or across every subject: the toggle sits in the results line. Clicking a hit shows its payload under the list, with a button to open the subject it came from; the same holds for the list of a branch and for several subjects watched at once. With a persistent history the search runs on a full-text index, so a word or a prefix like `convey*` is fast even over days; a fragment that the index cannot express falls back to a scan and still finds it.

## History and time ranges

The rail beside a payload is the recorded history of that subject, newest first, and it pages backwards as it is scrolled: a thousand to begin with, then 500 at a time from memory and 2000 at a time from the persistent copy, up to 10 000 in the tab. It reads past the edge of memory -- memory holds the newest few thousand messages of a subject, and a byte budget shared with every other subject cuts a busy one to far fewer, 2 083 of 14 336 on a running demo -- so the paging carries on in the database, across server restarts included. "No older messages" is said only about messages that were never recorded.

Scrolling back holds the payload viewer on the message being read instead of letting every arrival replace it; the badge says so, and scrolling back to the newest, or one click, follows the live tail again. The rail shows from the first message, not the second: it is also the way to what was recorded before the tab was opened.

The list below a branch, the search results and the merged list of several watched subjects page the same way, 200 at a time. Each has its own cursor: a node's own messages run out at a different point than everything below it, and a search at yet another.

### Time ranges

With a persistent history the subject detail carries a range picker: 15 minutes to 30 days back, a custom window to the second, or a window dragged out of a chart, named in the row where it was chosen. A range is the same view as the live feed with the messages of that period -- the same rail, payload viewer, trends, chart and schema -- and the search, the schema and an export follow it.

Picking a range shows the range's own total from the first answer, counted on the server from the index without reading a payload, and the view then fills itself in up to 50 000 messages without being scrolled. A figure that climbs while it is being read is worse than none; with a payload filter the total is left out, because only reading the messages can say how many it keeps.

Once there is a window, three buttons next to the presets widen it by double around its middle, or step it half a window earlier or later, never past now.

## Persistent history

A SQLite copy of every message alongside the one in memory: on by default in the desktop app, a setting (the gear at the bottom of the rail) everywhere the server has a directory of its own, and pinned by `HISTORY_DB`. It is what time ranges, the full-text search and the long charts read.

Connecting restores the recorded subjects into the tree with their message count and their newest message, so a restart does not begin on an empty namespace and the payload filter works on those subjects right away. The count is what the database still holds, so it follows the retention. The rest stays on disk: the live view of a restored subject is empty until it sends again, and the range picker reads the recorded ones.

Writing to disk is the slower path. With the full-text index it sustains roughly 25 000 msg/s, without it four times that (`go test -bench BenchmarkTuning ./internal/history/`). A burst above that rate is buffered in memory -- 64 MB by default, a few hundred thousand small messages -- and only what does not fit is dropped, counted, and named in the status bar. Sustained overload cannot be buffered away: a queue that keeps growing postpones the loss and pays for it in memory. When something did not reach the disk the status bar says so instead of only turning a size amber, and the setting behind it lists what to change, cheapest first: narrow what is written, switch the full-text index off, raise the buffer. Remedies already in place are left out of the list.

**Retention** can be turned off entirely ("Forever (never delete)", or `HISTORY_RETENTION=0`): nothing is deleted by age and the database grows until the disk is full. It is the right answer for a recording made on purpose, and the one setting here that waiting cannot undo, so the hint under it says so instead of the usual "older messages are deleted once a minute". The range picker then offers "All" alongside the reaching-back presets, because with no retention there is no sensible upper one to stop at.

**A disk limit** bounds the database by size where the retention bounds it by age, and the smaller of the two wins: once the stored messages take more than the limit, the oldest go before their retention is up, checked once a minute, and the status counts them apart from the ones that aged out. The file stops growing there; it does not shrink again, because SQLite reuses the freed space for the next messages. It is the one answer to "Forever" that does not end with a full disk, and the hint under the retention says so.

**What is written** can be narrowed by a CEL expression ("Only write messages matching", or `HISTORY_FILTER`) over the same variables as a payload filter. It is the only one of the three remedies that lowers the write rate itself rather than making the writer faster: on a firehose where a handful of subjects matter, the disk copy stops being the bottleneck instead of merely coping with it. It never narrows the live view -- the feed and the tree show everything that arrives -- and what it leaves out is counted apart from what was lost. A filter over the subject costs about 250 ns per message, one that reaches into the payload about 3 µs.

## Export and replay

An export covers what is selected, not what has been scrolled to: with a time range active it pages the rest in from the server before writing the file, up to 200 000 messages, and says so if it had to stop there. The menu names the scope rather than a count.

Six shapes, because what an export is for decides its shape:

| Shape | What it is for |
|:-- |:-- |
| **JSON** | One array, for reading |
| **NDJSON** | One message per line with the payload as a document -- what `jq`, DuckDB's `read_json_auto()`, ClickHouse and BigQuery read without a second parse |
| **CSV** | The payload whole in one cell, headers included |
| **CSV, one column per field** | `payload.<path>` and `header.<name>` spread out, the one a spreadsheet or pandas can use as it is |
| **Payloads only** | The bodies alone |
| **Replay script** | For the `nats` CLI |

{% raw %}The replay script quotes for the shell, carries the headers, sends binary payloads through base64 and stdin, and escapes `{{` as `{{"{{"}}` -- `nats pub` expands Go templates in the body, so a payload holding `{{Count}}` would otherwise arrive as `1`.{% endraw %} The loaded messages can also be replayed straight through the publish API, with a pause and an optional subject rewrite.

## Events

<img src="{{ '/screenshots/events-dark.png' | relative_url }}" alt="The Events module: JetStream advisories read as a log, with severities" loading="lazy">

JetStream publishes an advisory for everything that matters -- a consumer that gave up after its last attempt, a message terminated, a stream that lost quorum, an API call that was refused -- and the system account does the same for clients and servers. They are ordinary messages on `$JS.EVENT.>` and `$SYS.>`, which is why they used to read as JSON in the subject tree; the Events module reads them as a log instead:

```
billing on ORDERS gave up on sequence 41 after 5 deliveries
billing on ORDERS asked for sequence 7 again in 30s
A JetStream API call failed: $JS.API.STREAM.CREATE.ORDERS
Stream ORDERS was deleted
```

"My message never arrived" is answered by one of those lines, not by a gauge. Twenty-odd types are named and carry a severity, so **Problems** hides the healthy API calls that make up most of the traffic; a search narrows by subject, kind or wording; a row opens its payload beside the list and its subject in the tree. An advisory nobody has taught the explorer about is still listed, with its type spelled out and the payload one click away -- a new event type is a thing that happened, and swallowing it is the one failure a log must not have. What the servers publish on a timer -- statsz, the per-message ack and latency metrics -- is not an event and is left out.

The list is empty for exactly one reason, and it says so: nothing is subscribed. Two buttons turn on `$JS.>` or `$SYS.>`, the second one needing a connection with a system account.

## Alerts

<img src="{{ '/screenshots/alerts-dark.png' | relative_url }}" alt="The Alerts module: what is firing, the rules behind it and the log" loading="lazy">

A rule watches a subject pattern for a condition. Five kinds, because the questions a plant asks are not all the same question:

- **An expression that holds** for a message, in CEL -- `payload.temp > 80`, `!valid` against a pinned schema.
- **A silence**: a subject that stopped sending, with a timeout or with the rhythm learned from the subject itself (below).
- **A count over a window**: fewer than ten messages in the last minute, more than a thousand in the last five. A single message cannot say that too few arrived; the engine's clock can.
- **A threshold over a window**: the average, minimum or maximum of a field over the last five minutes above or below a value. One reading over 80 is a spike, five minutes over 80 is a problem, and a rule on the reading alone cannot tell them apart.
- **A value that stopped changing**: the field, or the whole payload, reported again and again without moving for ten minutes. A sensor that is stuck sends on time, which no other condition can tell from one that is fine.

A rule can be written from the Alerts module, or straight from the subject it is about -- the overflow menu of a subject opens the dialog with the pattern and the name already filled in, so only the condition is left to say. The backend evaluates the rules on the message path, so they keep working while no browser is open. The window conditions cost the same whether a subject sends once an hour or a thousand times a second: sixty buckets per subject and rule, whatever the window.

A silence can be watched with a timeout -- "report this subject after 60 seconds" -- or by **learning each subject's own rhythm**. One timeout cannot be right for two thousand subjects sending at a dozen rates: set it for the meter and a sensor can die for a minute unnoticed; set it for the sensor and the meter alerts every hour. With the learned threshold the engine keeps the last sixteen gaps per subject and reports it after ten times the usual one -- the upper quartile rather than the average, because a subject that sends a burst every minute has many tiny gaps and a few big ones. A subject that has not sent at least eight times has shown no rhythm and is never reported, and the timeout stays useful next to it as a floor.

**Where it goes.** A webhook receives a POST on every state change -- as plain JSON, or in the shape a Slack or a Microsoft Teams incoming webhook expects, so neither needs an adapter in front of it. Recipients listed on the rule get an email through the `SMTP_*` settings of the server; without them the log says so instead of failing quietly. A rule can be **muted** for a quarter of an hour or a day: its changes stay in the log and out of the channels and the toasts. A **maintenance window** does the same for a planned time and a set of subject patterns -- a rebuild, a firmware update, a line that is down on purpose -- and what is still true when it ends is sent then, because the window was there to hold the alerts back, not to lose them.

The Alerts module lists what is firing right now, the rules with the number of subjects each one matches, the maintenance windows, and a log of state changes. An active alert can be **marked as seen**: it stays until it resolves, carries who saw it, and no longer counts on the rail badge, which counts the alerts nobody has seen yet and that are not muted. A rule can be tried against the recorded messages before it is saved, which answers "how many of my messages would this match" without waiting. A new warning or critical alert raises a toast, unless it is muted.

## Message detail

<img src="{{ '/screenshots/diff-dark.png' | relative_url }}" alt="The diff of a message to the one before it, under the payload" loading="lazy">

- JSON, raw, hex and base64 views; a payload that is XML or HTML is offered as itself, indented by its tags and never rendered -- a payload is someone else's text, and this window is not the place to run it
- History of the last messages; **diff to the previous message**, or against a message held with "Compare to this": "what changed just now" is one question, "what changed since it was still working" is the other, and that message is rarely the one before
- **The same payload again** is marked ×2, ×3 in the lists. A repeated `Nats-Msg-Id` is already called out, and it catches what NATS knows about; a retry storm looks different -- the identical payload seconds later with a fresh id, doubling counters while the rows differ by their timestamp alone. A subject whose payload practically never changes is left alone, because that is a level rather than a retry
- Headers with their meaning: the ones NATS sets explain themselves -- the deduplication key, the publish preconditions, the rollups, where a sourced message came from -- and a `Nats-Msg-Id` seen twice among the messages on screen is marked
- Payload decoders: rules per subject pattern decode MessagePack, Protocol Buffers (paste the `.proto`; the message types it defines are offered under the field, and a file that does not parse says so there) or Avro (paste the schema) into the JSON tree; the rules are kept with the other settings. A protobuf rule works in both directions -- the same `.proto` encodes a payload written as JSON in the publish form, so Sparkplug B and its like can be sent as well as read
- **A decoder of your own**: a rule can carry the body of a JavaScript function instead of a schema, for a house format no library knows. It gets the bytes and helpers with a DataView and `text()`, `json()`, `hex()`, and whatever it returns is shown as the payload, an object becoming the tree. It runs in your own browser, like a userscript, and only for the rules you wrote
- The decoded value reaches the lists too, not only the opened message: the subject tree, the history rail, the message table and the merged view show the fields rather than the word "binary", decoded once per payload and bounded, so a subject whose payloads are all protobuf is no longer a history of identical rows
- **Protobuf without its `.proto`**: a binary payload that parses as a protobuf message is offered as **Fields** -- field numbers as keys, repeated fields as arrays, nested messages as subtrees, which is `protoc --decode_raw` in the panel. The guesses are named above the tree rather than hidden: length-delimited bytes read as text where they are printable and as a nested message otherwise, a 64-bit field as a double where that is a number someone would write down, and a varint past 2^53 as a string because a number would round it
- Click a number in the JSON to chart it over time as line, area, step, bars or dots
- Click a point in that chart to see the message behind it: the value decides which one, so a peak opens the message that caused it. Points older than what the browser holds are fetched from the persistent history
- The other way round too: the message currently shown is marked in the chart, and its value and time head the chart instead of the newest ones. Picking another message in the history rail moves the marker with it
- Publish drawer with templates and recent sends

### Charts

A chart is fetched from the server already reduced -- up to 10 000 messages per subject, from memory and, where memory falls short, from the database -- and it keeps moving between two answers: min/max appends every message as it arrives, and the other reductions continue in the buckets the server used, a point per bucketful, so an average never stands next to a raw value. Only the minute rollup waits for the server, whose buckets are the clock's.

- **Delay from the producer's clock**: where a payload carries the moment it was made, the difference to its arrival is charted like any other field -- the one figure that says whether a hold-up is upstream of the explorer. Only a value near the message's own time counts as its clock, and a negative delay is shown as it is: a producer running ahead is a clock problem, not a healthy zero
- Several fields at once: clicking a second number adds it rather than replacing the first, up to six. Separate charts by default, each with its own axis; "One chart" overlays them, scaling fields of different units to their own range with the axis in per cent while the values above it stay real
- Seven reductions per bucket, chosen next to the chart: min/max (the default, and the only one that never hides an outlier), avg, min, max, sum, count and rate per second. Rate is what makes a counter readable -- a field like `parts_produced` is a staircase whose slope is the number anyone wanted; a decrease reads as no change, so a restart does not spike the chart
- Drag across a chart to zoom into that stretch of time. The drag sets the time range, so the history, the search, the schema and an export follow it, and the server reduces the field over the shorter window -- zooming in really does show more, it does not stretch what was already drawn. The window is named in the range row as soon as it is chosen, and "Custom" always opens on what is on screen -- the dragged window to the second, the selected preset, or the last hour while live -- so a rough drag can be corrected rather than typed out again
- A silence is drawn as a silence: where nothing was sent for more than about four times the usual distance, the line stops and starts again on the other side. Joining the two ends would draw a steady ramp across the outage, which is exactly what a healthy sensor looks like
- Over more than six hours the points come from minute aggregates the writer keeps alongside the messages -- minimum, maximum and average per minute and numeric field -- so a week is a few hundred points instead of a few hundred thousand, and the chart says "per minute". The same reduction is applied there, so the meaning does not change with the range. Unless those aggregates span a single minute: then there is nothing to reduce, and the messages are read instead, with their real times

## Schema

Every subject carries a derived schema under its payload: which fields the JSON messages contain, their types with counts, how often each field appears, its value range or enumeration, and an example. Nobody maintains it; it is read from the recorded messages and refreshes every ten seconds.

Whether a number is whole is read from how it was written, not from what it happens to be: `21` is an integer, `21.0` and `1e3` are not, and a field that has carried both is a number. JSON has one number type, and a field taken for an integer because the sensor sat on 21.0 all morning is a schema that rejects the first 21.5. A string field is named `date-time` when every sample of it was an RFC 3339 timestamp. Payloads with more than 200 paths are reported as far as they go and say so, rather than letting a cut list pass for the whole shape.

When the newer half of the messages looks different from the older half, the section is marked with drift and the changed fields say what happened: a type that changed, a field that is no longer sent, or one that just appeared. That catches a device or gateway whose output silently changed, which otherwise only surfaces when something downstream breaks. Drift needs at least five messages per half, so an optional field or an integer that becomes a decimal is never reported as a change.

Once a schema is pinned, every message in the history rail and in a branch list carries its verdict: a green edge while it matches, a red one when it breaks the reference, and what differs on hover. A subject with nothing pinned shows nothing -- "no reference" is not "matches the reference".

**Pin as expected** turns the description into a reference. A pinned schema belongs to a subject pattern and is checked against every message from then on: `valid` and `violations` become available in every CEL expression, so `!valid` narrows the subject tree, the history, a time range and the search to the messages that do not match, and the same expression is a complete alert rule. The panel says how many of the sampled messages fail and jumps to them, and the publish form warns before sending a payload that would not match. Types and required fields are enforced; observed ranges are not, because a range from 200 samples is not a rule, and an unknown field only counts when the schema was pinned strict.

**Copy as** puts the schema on the clipboard in a form another project can use: a **JSON Schema** (draft 2020-12) for validators and code generators, or a **TypeScript interface** to paste into a consumer. Fields present in every message become `required`, the others optional; a string field with a small set of observed values becomes an enumeration; observed ranges and how often a field appeared are written as descriptions, not as constraints -- a range seen in 200 messages is not a rule; a field whose every sample was an RFC 3339 timestamp carries `"format": "date-time"`, which is the one string shape worth naming. Both carry a header saying what they were derived from. `GET /api/schema?subject=…` returns the same data as raw JSON for scripts.

## JetStream

<img src="{{ '/screenshots/jetstream-light.png' | relative_url }}" alt="A stream with its limits, configuration and placement, in the light theme" loading="lazy">

- Streams: list, create, edit, purge, delete; page through messages from the newest sequence; live tail; delete single messages
- The form covers the whole configuration: limits and switches, compression, persist mode and placement, a mirror or sources with filters and starts, republishing and a subject transform, metadata and consumer limits, the NATS 2.11 and 2.12 options. What cannot change after creation is disabled, not hidden
- A page of messages narrowed to a subject, wildcards included: the server skips to the matches, so a rare subject in a busy stream costs no scan. "Last message on this subject" opens the newest one straight from the stream
- The configuration as the server's own JSON on the clipboard, which `nats stream add --config` reads; a new stream started from an existing one; sealing, behind a confirmation, because there is no way back
- **Backup and restore**: a zip of the stream's snapshot, laid out the way the `nats` CLI lays a backup out (`backup.json` beside the archive), so either tool restores it. Restored, the stream is back with every message; it must not exist yet, and its name cannot change on the way
- Consumers: list, create, delete, state, and pause/resume -- a paused consumer delivers nothing until its deadline and resumes by itself (NATS 2.11)
- KV/Object backing streams (`KV_*`, `OBJ_*`) hidden by default behind a toggle
- **Relations**: with no stream open, the module shows how the streams hang together -- the subjects each one stores, which stream mirrors or sources which (with the lag), a stream of another domain or account copied from, the consumers of each with what they have not delivered and not had acknowledged, and where a stream republishes. Streams stand in columns by how far they are from the publishers. A click opens a stream; the icon in the list header comes back here
- **Side by side**: Ctrl-click (⌘ on a Mac) a stream, a bucket or a store, or use the icon on its row, and it opens beside the one already open, each with its own tabs, keys and selection; the panes swap or close from the bar above the second one. A narrow window shows one
- Jump to a point in time in a stream, export the page, replay it
- Sequence gaps: the overview names the sequences between first and last that the stream does not have, as runs. A delete, a purge up to a sequence or a per-subject limit leaves a hole, and a consumer walking past it has not missed anything -- which is the thing that is hard to tell from outside
- The message table's seq, time, subject and size columns are dragged to width by the line between the headers, which runs the length of the table while it is being aimed at; a double-click restores the default and the widths are remembered
- The Seq header sorts the page newest first or oldest first
- A number in an opened message charts that field over the last 500 to 50 000 messages of the stream, for the row's subject or across all subjects, read and downsampled by the backend (`GET /api/streams/{name}/series`)
- **JetStream domains**: a connection can carry a `jsDomain` or API prefix (leaf nodes behind a hub and vice versa), and the JetStream, KV and Object Store panes have a domain switch for ad-hoc changes

<img src="{{ '/screenshots/relations-light.png' | relative_url }}" alt="How the streams hang together: a mirror, an archive sourcing from two streams, and the consumers of each" loading="lazy">

<img src="{{ '/screenshots/beside-light.png' | relative_url }}" alt="Two streams side by side, each with its own tabs" loading="lazy">

### Consumers and replication

<img src="{{ '/screenshots/consumers-light.png' | relative_url }}" alt="A consumer with its lag, what it has delivered and the message it is waiting for" loading="lazy">

A consumer row carries its lag, the distance between the stream head and what the consumer has delivered, with a warning arrow when the backlog grew over the last samples. Opening a row shows pending and ack-pending over time, sampled on every refresh of the list, and says in words where the backlog is going: "3 400 pending, catching up at 40/s -- empty in about 1 m 25 s", or "growing by 12/s -- not catching up at this rate". A least-squares line through the samples gives both numbers; under four samples it says what it is waiting for rather than inventing a rate from one poll.

It also names what the consumer is waiting for. An ack floor cannot move past a message that is never acknowledged, so a stuck consumer is nearly always stuck on the oldest of its unacknowledged messages and everything else waits behind that one. The row names it -- sequence, subject, payload, how long ago it was stored -- and lists the window behind it. A filtered consumer sees only the subjects it takes.

A stream that mirrors or sources from another says so, with the lag and the time since the last activity, and every stream lists which other streams copy from it. Each name is a link to that stream.

**What a consumer would get.** An open pull consumer offers its next messages, handed over as a client would get them and not acknowledged: each carries its ack subject, and what is said to it here -- ack, nak, nak in a minute, term -- is what a client would say. It is `nats consumer next --no-ack` with the verdict in the hand of whoever is looking: the way to see what a stuck worker is being fed, and to term away the one message it chokes on. Until something is said the message is in flight like any other, and comes back after the ack wait. The consumer form carries the rest of what a consumer can be told as well: several filter subjects, a backoff per attempt, the inactive threshold, headers only, a deliver subject and group for a push consumer, a start time, metadata.

## Key-Value

<img src="{{ '/screenshots/kv-dark.png' | relative_url }}" alt="A Key-Value bucket with a key, its value and its revisions" loading="lazy">

- Buckets with history size; keys with current value, revision and full history
- Create, edit, delete and purge keys; create, edit and delete buckets -- the limits, the TTL, the replicas, the sources and the metadata change after creation, the name, the storage and the history do not. A bucket can mirror another, in this or another domain, or source from several; the backing stream can be compressed
- **A save checks the revision it read.** The editor opens on a revision, and the put goes through only if nobody wrote in between; otherwise the server names the current revision, the entry is read again, and nothing is overwritten unseen. "Only if the key is new" does the same for a first write
- **Many keys at once**: tick keys in the list, or every key shown, and delete or purge them in one go; what failed is named, the rest is gone
- **Changes as they happen**: the watch that keeps the list current also fills a log of every put, delete and purge while the bucket is open, narrowed by a key pattern, each row opening its key
- Live updates through a server-side watch

## Object Store

<img src="{{ '/screenshots/objectstore-dark.png' | relative_url }}" alt="An object store with its objects, their sizes, chunks and digests" loading="lazy">

- Stores with size and chunk count; objects with description, digest and modification time
- Drag & drop or file upload (streamed), direct download, delete objects and stores
- The upload shows its progress per file -- the bytes sent, the share, which file of how many -- and can be cancelled; once a file is sent the server still writes its chunks, which the bar says. Every file goes up as raw bytes whatever its type, so a `.json` file is stored as itself
- Objects ticked and deleted many at once, with what failed named; a store sealed, after a confirmation, takes no more uploads

## Services

<img src="{{ '/screenshots/services-dark.png' | relative_url }}" alt="A micro service with its endpoint, request count and processing time" loading="lazy">

- Discover NATS micro services (`$SRV.INFO`, `STATS`, `PING`), see endpoints, request counts, errors and processing time

## Requests

<img src="{{ '/screenshots/requests-dark.png' | relative_url }}" alt="A request template run 400 times, with latency percentiles and the histogram of the replies" loading="lazy">

- Saved request templates in the sidebar: name, publish or request/reply, subject, headers, payload, timeout
- Create, edit, duplicate, delete; import and export as JSON to share collections
- **Repeated runs**: send a template up to 10 000 times with parallel senders and an optional pause; read sent/ok/errors, throughput and the first replies
- **The payload says what it is**: JSON, Text, XML, HTML, Hex, Base64 or Protobuf. The four text formats travel as they are typed and decide what is checked and what "Format" tidies -- JSON and XML are parsed and indented, HTML claims nothing because HTML parses whatever it is given, Text is left alone. Hex reads `de ad be ef`, `DEADBEEF`, `0x` and colons alike; Base64 ignores the line breaks of a pasted block; Protobuf takes JSON and encodes it with the `.proto` of the payload decoder whose pattern matches the subject. The three byte formats are encoded in the browser, so the counter shows the bytes that will travel rather than the characters typed, and half a hex byte refuses to send where a text payload that does not parse is still sent -- reproducing what a broken producer did is the reason the form exists
- Variables replaced per message in subject, payload and headers: {% raw %}`{{i}}`{% endraw %} (counter), {% raw %}`{{ts}}`{% endraw %} (unix milliseconds), {% raw %}`{{uuid}}`{% endraw %}, {% raw %}`{{rand:MIN-MAX}}`{% endraw %} -- in a repeated run and in a single send alike

A run reports its latency as minimum, average, p50, p95, p99 and maximum, plus a histogram of where the replies landed. The shape matters: a summary hides a run where most replies are fast and a few sit on the timeout.

**A template can be a test.** An expectation on it -- a CEL expression every reply must satisfy, `payload.status == "ok"`, and a latency the p95 must stay under -- turns a run, or a single request, into a verdict: passed, or how many failed and why, every error and every refused reply counted. The same collection, exported as JSON, runs from a terminal:

```bash
nats-explorer run --server nats://localhost:4222 --creds ops.creds collection.json
nats-explorer run --only smoke --json results.json collection.json
```

Every template is sent the way the module sends it, with the same executor and the same verdict; `PASS` or `FAIL` per line with the counts and the reasons, and an exit code of 1 as soon as one fails, which is what a CI step needs. `NATS_URL`, `NATS_CREDS`, `NATS_USER`, `NATS_PASSWORD`, `NATS_TOKEN` and `NATS_NKEY` stand in for the flags. A protobuf payload is encoded with the browser's decoder rules and is the one kind the terminal cannot send.

## Monitoring

<img src="{{ '/screenshots/monitoring-dark.png' | relative_url }}" alt="The monitoring dashboard with the throughput history" loading="lazy">

- Server health strip: CPU, memory, connections, subscriptions, slow consumers, traffic, routes and leaf nodes
- Throughput history: messages/s and bytes/s in vs out, JetStream API calls and errors, connections, subscriptions, CPU
- JetStream usage, subscription statistics, client connection table
- Cluster routes and leaf nodes with RTT, subscriptions and traffic per peer

The monitoring URL defaults to port 8222 of the first server and can be set per connection.

## Cluster

- Every server of the cluster with version, uptime, CPU, memory, connections, subscriptions, traffic, routes and JetStream usage; the meta leader is marked
- JetStream meta cluster: leader and peers with current/lagging/offline state
- Every stream with account, storage, replicas, leader and placement per peer
- Needs system-account (`$SYS`) credentials on the connection; without them the module shows the connected node only and says so
- **Operations**: through the system account a server reloads its configuration file and the JetStream meta leader moves to another server; a stream's or a consumer's leader steps down, and a peer that is gone for good is removed from a stream's group so the meta leader places a new replica. Each asks first and passes the server's answer on
- A second tab lists the per-connection server details, the **NATS connections** the explorer holds for it right now -- one for the API, one for the subscriptions (`live`), one for the system account when it has credentials -- with state, server, client ID, uptime and reconnects, and its **connection log**: what happened to the connection's NATS connections -- the API's, the subscriptions' (`live`) and the system account's -- with time, server, client ID and what was said:
  - connected and reconnected, with the server's name, version and cluster, TLS version, authentication, SSH bastion and the measured round trip; a reconnect also says how long the outage lasted and how many attempts it took
  - disconnected, with the client's error, how long the connection was up, what it received, and the rate of the last five seconds
  - failed reconnect attempts: the first, each new error and every 30th, so a long outage does not push everything else out
  - the server's own reason for a drop, asked afterwards, e.g. "Slow Consumer (Pending Bytes)", with what the server sent over that connection, what was still queued for the explorer when it was closed, and how many messages therefore never arrived
  - lame duck mode (the server is going down and asks its clients to move), the servers of the cluster as they are learnt, asynchronous errors such as a permission violation or a slow consumer on the explorer's side with how far it is behind, a connect that failed, and the close
  - the last 200 events per connection are kept in memory, also after a disconnect, and download as a `.log` file; the same lines go to the server's output (`docker logs`, the journal) as `connection <name> [<link>] <event> …`
- **Topology**: the third tab draws who is connected to whom -- each cluster a box with its servers, the routes between them, the gateways arcing from cluster to cluster, the leaf nodes below their hub -- from every server's own `routez`, `gatewayz` and `leafz` (`GET /api/cluster/{id}/topology`). A server that did not answer but is known from the other side of a route or a gateway is drawn dashed, a gateway that is configured but not connected in red, and a route only one side reports dashed. Below the picture the gateways (direction, state, the server on the other side, RTT, uptime, idle, pending bytes, traffic), the routes (their connection pool summed up) and the leaf nodes (account, address, RTT, compression) as tables; a click on a server or a cluster narrows them to it. An RTT over 50 ms and pending bytes are counted under Attention. Without system-account credentials only the connected server's side is shown, and the page says so

## Connections

<img src="{{ '/screenshots/connections-dark.png' | relative_url }}" alt="Several NATS servers side by side in the connection switcher" loading="lazy">

- Several servers at once, colour-coded; switch between them
- Authentication: none, token, username/password, NKey seed, credentials file (JWT)
- **Through an SSH bastion**: a server reachable only through a jump host is dialled through one SSH session to it, every connection of the NATS client included, so the servers are named as the bastion sees them. Password or private key; the bastion's host key is pinned once it was seen, which is what the first connection shows it for
- **From a `nats` CLI context**: the desktop app offers the contexts of the machine it runs on as a starting point for a connection, with the credentials and certificate files a context names read in, and what could not be read named. A server does the same only when `NATS_CONTEXTS_DIR` points it at a directory, because an admin of a shared explorer must not be able to read files off the server by naming them in a context
- TLS with CA certificate, client certificate and key (pasted or loaded from files), plus an insecure mode for test setups
- Optional system-account credentials for the Cluster module
- Monitoring URL, JetStream domain / API prefix per connection
- "Connect when the server starts": with `STORAGE_DIR` the backend opens marked connections itself, so history and metrics collect without a browser
- Every pattern can be removed, `>` included: a connection then receives nothing and says so, which is what publishing, JetStream or KV work needs on a busy cluster. Opening a connection without naming any pattern still subscribes to `>`
- The subject filter completes as you type: the rest of the term stands faintly behind the cursor and Tab (or the right arrow) takes it, one segment at a time for a dotted path. There is no dropdown -- the tree is the list of matches, and it stays visible
- Changing the subscriptions keeps everything already collected, including the subjects of the pattern that went. The tree is what the connection has received, not what it is listening to at this instant: a subject that arrived is a fact, and unsubscribing only stops the next message -- its rate falls to zero and its messages stay readable. Emptying the tree is its own action, and asks first
- Subscriptions are managed live in the Subjects pane: one row per pattern with the subjects it matches and its message rate, a field to add patterns (comma or space separated; adding a concrete pattern replaces the catch-all `>`), an X to unsubscribe, and toggles for the system subjects ($SYS, $JS, $KV, $SRV). Every change applies at once without reconnecting and is remembered in the saved connection

## Updates

Once a day the explorer asks GitHub's release listing whether a newer release exists -- one request, nothing sent but the request -- and shows it as a link in the status bar. The desktop app has no store to tell it, and a server left running for months has nobody looking. The setting switches the question off.

The desktop app puts the new release in place itself when asked. **Update** beside the link downloads the one file this installation needs and installs it only when the release's `SHA256SUMS.txt` carries the signature of the release key and the file has the checksum listed there; the checksums alone come from the same place as the files, so whoever could swap one could swap both. Then **Restart for v…** closes the window and opens the new version. A restart ends the live views, so it never happens unasked; the app runs on until then, and starts as the new version next time either way.

| Installation | What is replaced |
|:-- |:-- |
| Windows, installer or portable zip | The `.exe`; *Installed apps* shows the new version |
| macOS | The `.app` bundle where it lies. Not a copy macOS runs from *Downloads*: move it to *Applications* first |
| Linux AppImage | The AppImage file |
| Linux `.tar.gz` | The binary |

**What stays.** An update replaces the program and nothing else. Saved connections, request templates, preferences, the credentials in the system keyring and the persistent history live in the settings directory (see [Installation]({{ site.baseurl }}{% link installation.md %})) and are there after the restart as they were. The connections that were open open again by themselves -- the saved ones; one that was never saved exists only in the window that closed. Messages that arrive during the few seconds of the restart are not recorded, and with the persistent history switched off what was kept in memory goes with the window, as on any close.

**Going back.** The version an update replaced is kept next to the installation (hidden, one version), and *Settings → Updates → Back to v…* puts it back, for a release that does not work out; the newer one is kept in its stead, so the same button then goes forward again. It runs from the next start or the restart offered there. The data stays where it is: an older version reads what a newer one wrote as far as it knows it.

**Without internet**, *Settings → Updates → Install from files…* takes the release from a stick instead: the package this installation needs -- the settings name it, e.g. `nats-explorer-desktop-<version>-windows-x64.zip`, the `.zip` and not the installer on Windows and on macOS -- together with `SHA256SUMS.txt` and `SHA256SUMS.txt.sig` of the same release, downloaded on another machine. The checks are those of the download: the signature, the checksum and a version newer than the one running. The package is recognised by its checksum, so a copy renamed on the way is fine. Then the same restart.

A `.deb` belongs to the package manager, a folder the user cannot write to belongs to whoever owns it, and a server, a container or a Helm release to whoever runs it: they keep the link, and its tooltip says why. On a server it says how instead: a container through its image (`docker pull`, then recreate it), a pod through `helm upgrade`, a binary by replacing it ([Updating a container]({{ site.baseurl }}{% link installation.md %}#updating-a-container)). 0.6.1 and older have no button and are updated by hand once. The public half of the release key is [`go-server/internal/update/release-key.pem`](https://github.com/blanpa/nats-explorer/blob/main/go-server/internal/update/release-key.pem); `openssl pkeyutl -verify -rawin -pubin -inkey release-key.pem -in SHA256SUMS.txt -sigfile SHA256SUMS.txt.sig` checks a download by hand.

## Security

- `AUTH_TOKEN`: one shared token, entered once in the UI
- `AUTH_USERS`: accounts with the roles `admin` and `viewer`; the UI shows a login and hides the write actions from viewers, the backend rejects their writes with `403`
- Sessions are HttpOnly cookies set by `POST /api/login`; no credential sits in the websocket URL or in browser storage
- `GET /metrics` for Prometheus, protected like the API
- **Single sign-on** through an OpenID Connect provider -- Keycloak, Entra ID, Okta, Google, Authentik -- with the authorization code flow, PKCE and a nonce. A group claim makes an admin or a viewer, or keeps someone out; another claim can narrow the connections a user sees
- **Rights per connection**: an account, a personal token or a single sign-on user can be narrowed to some connections by name. It sees those and no others -- in the connection list, behind every API call, on the websocket, in the alerts -- and may not open a connection under another name, act on all of them at once or change the alert rules, which hold for all
- **Sessions survive a restart** where the server has a directory of its own, so a deploy does not log everyone out
- **Personal API tokens**, one per script or scraper, with a name and a role, made in the settings and shown once; each is revoked on its own, instead of rotating the shared `AUTH_TOKEN` for all. Sent as `Authorization: Bearer ne_…`

## Support bundle

The package icon in the monitoring header writes one zip: the recorded messages of a time range, the server snapshot of that moment (varz, jsz, connz, subsz, routez, leafz, healthz), the streams with their consumers, the KV buckets and the connection log. The export menu of a subject offers the same for that subject and everything below it. Without a persistent history only what is in memory can be exported.

"Open support bundle" in the connection switcher reads such a file back. It appears as a read-only connection marked "bundle": the subject tree, the message history, the payload filter, the schema and the charts work on it exactly as on a live server, and nothing can be published through it. The monitoring module shows what the file contains instead of polling a server. Closing the bundle drops its messages again; the file stays.

That way an incident can be looked into without access to the system: whoever has the file has the data.

## Audit log

Every write under `/api` is recorded with the account, the object it acted on, the source address and the result: publishing, creating, editing, deleting, changing subscriptions or connections. Reads are not recorded, refused writes are, so a viewer who tried something shows up too. The log lives in the settings directory as `audit.log` when there is one, otherwise in memory, and only an admin may read it.

## Performance

The design is that a tab pays for what is on screen, not for what the server sees.

- The browser only receives the messages of the subject or branch it looks at. The backend records every message in a bounded history (`HISTORY_MB`, 256 MB by default, at most 10 000 messages per subject) that a tab fetches on selection, so traffic and browser memory scale with the selection rather than with the traffic
- Per tab at most 50 msg/s per subject and 2000 msg/s or 2 MB/s in total reach the browser; the first message of a subject per second wins over repeats
- The websocket lives in a web worker that decodes the MessagePack frames, keeps the tree and coalesces the feed; the main thread only renders. Message batching (100 ms), compressed frames, and virtualized tree, history and branch lists
- The explorer itself can be too slow a reader: when the subscriptions match more than reaches it in time, over a WAN link, a bastion or on a busy host, the NATS server closes its connection as a slow consumer, and each reconnect runs into the same. The subscriptions therefore run on a NATS connection of their own (`nats-explorer (live)`), so only the live feed is interrupted while streams, KV and requests carry on; a server that refuses a second connection gets one, shared, and so does one that will not take the live connection back after a drop. A live connection that keeps dropping within a minute of connecting waits before it comes back -- from the second drop in a row, 4 s, 8 s, … up to a minute -- so a slow consumer does not cost the server a full buffer every few seconds; the status bar counts down. The first drop, a lame duck shutdown and a drop the server explains as anything but a slow consumer are followed at once, so failovers and rolling restarts lose nothing. Without patterns there is no live connection at all. After a reconnect the explorer asks the server for the reason (system account, or monitoring port) and says "slow consumer" in the status bar and the subscriptions panel; narrower patterns than `>`, or an explorer next to the server, are the fix
- Every NATS connection pings every 20 s, so one that died without a word is noticed within about a minute; connections opened at start keep trying a server that is not up yet
- The server keeps the subject tree and sends a tab only the branches it has expanded, as a flat delta of what changed; the filter runs on the server over the whole namespace. Module switches are served from a result cache and refreshed in the background

Measured on a development machine, eight cores:

| | |
|:-- |:-- |
| 5 000 subjects at 20 000 msg/s, tree fully expanded | backend ~9 % CPU, browser main thread ~4 % busy, no long tasks, 21 MB JS heap |
| the same with the default view (first level open) | 1.5 % and 6 MB |
| 5 000 000 messages at 340 000 msg/s over 5 000 subjects | all counted and recorded, at about one of eight cores -- the limit in that test was the publisher, not the explorer |
| the SQLite copy | ~25 000 msg/s with the full-text index, four times that without it |
