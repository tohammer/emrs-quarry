# 0031 — Targets of links outside are looked at for requests, by a thread of their own

Date: 2026-12-29
Status: accepted; amends ADR 0030

## Context

A symbolic link to a file is an entry while the file is there. When the file
is outside the watched directories, no event tells that it appeared or went.
The watcher thread looked at all links after any change in the project, so
the index was wrong until something else changed. The look also ran where
events are handled: a target on a file system that does not answer stopped
the watching of the project.

Watching the directories of the targets was ruled out by the author: they can
be busy ones, such as the home directory.

Options for where to look, given that a request asks for it as it does for
the look at the root (ADR 0028):

- **Every look on a thread of its own, which also makes the changes.** Two
  threads then change what the index has for a link, and each needs the
  ignore rules. A link that an event removes while a look finds its target
  needs an order between them.
- **The thread only looks; the watcher thread makes the changes.** One more
  step for a finding, but one order for all changes.
- **One thread per disk**, so that a hang stops only the links to that disk.
  Which disk a target is on is not known before it is looked at, and each
  disk that hangs would hold a thread.

## Decision

The second, with one thread per instance.

- The watcher thread sorts the links: those that lead to their target through
  known directories only, it looks at itself, after changes as before. It
  finds out by reading the links one after another, which touches only the
  project's disk. All others *lead outside* and are left to the thread
  `quarry-links`. Every such look sorts all links anew: a link can have been
  replaced by one that leads outside, or to one, before the event comes, so
  what it was does not say that it can be followed. After a full walk there is
  a look too, because the walk can end the watching of a directory. Between two
  looks requests go by the last sorting. Links that a walk met for the first
  time are not looked at for requests before the look after that walk.
- A request asks for a look at the links that lead outside. There is one at
  most every 500 ms, and after each the thread rests 20 times as long as it
  was busy. A request that is too early makes a look due, so the last change
  is not missed when no other request follows.
- The request waits for the look and the one at the root together, for 200 ms.
  It does not wait when looks are known to be slow: the last took more than
  20 ms, or its answer more than 200 ms. Nor does it for the first one after a
  walk.
- A finding belongs to one meeting of the link with a walk or an event. When
  the link was met again since, the finding is dropped.
- The changes reach the service as messages, like all others. They are behind
  the request that waited, so the service puts the request behind them instead
  of applying them out of order. Each such request has a message of its own,
  because other changes can come between two of them.
- While the thread hangs, at most one message about changes in the project and
  one about new links wait for it, however much changes.
- Targets that the thread waited for more than 200 ms come last in the next
  look, and that time does not count for the rest.

## Consequences

- On a disk that answers, a target that was deleted, created or replaced is
  right in the answer to the next request, unless there was a look less than
  500 ms before; then a `(:changed)` event follows.
- A project whose links all stay inside, or without links, pays nothing at a
  request, but for one waiting thread per instance.
- Measured on 2026-12-29 (local disk, warm cache, busy laptop): a look at 1,000
  links outside takes 2.5 ms, at 10,000 links 27 ms. A query every 20 ms on an
  index of 10,000 files and 0, 1,000 or 10,000 links has the same p50, p95 and
  p99 as before, within the noise. From about 7,000 links on, requests do not
  wait for the look, and a change is in the answer to a later one.
- To sort 10,000 links and look at the targets inside takes the watcher thread
  60 to 80 ms (busy laptop), after which it rests 20 times as long. Requests do
  not wait for it: with 10,000 links that all stay inside, the slowest request
  in the 1.7 seconds after a new link took 0.5 to 2 ms (medians of 12 links).
- While a target hangs, one thread does, however many requests come, and the
  first request waits 200 ms. No link that leads outside is followed until the
  disk answers, also none to another disk: the thread that would look at them
  could hang too.
- A full walk still looks at every target itself, since its index must be
  complete at the end. It hangs with the target, which is a slow walk to Emacs
  (ADR 0030).
- A new link that leads outside is in the index a moment after its event, not
  with it.
