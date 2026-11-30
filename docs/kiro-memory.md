# Kiro CLI Memory

Where Kiro CLI keeps its memories, what the database looks like, and how to carry memories into an OpenAB agent pod.

Each fact below is labeled:

- **Measured**: observed on kiro-cli 3.4.0 (agent engine v3) on 2026-11-29, on a laptop and in an openab-pty pod.
- **Documented**: stated in Kiro's official docs, linked at the point of use.

> **Note:** The storage layout and schema below are observed behavior, not an official or stable interface. They can change between kiro-cli releases. Re-check them after an upgrade before you rely on them.

## Overview

- Memory is stored in a local SQLite database (measured). [Documented](https://kiro.dev/docs/memory/): memories are stored locally per user account, not per workspace, and Kiro IDE and Kiro CLI on one machine share them.
- The official docs describe no export, import, or sync procedure. The procedure in this page is derived from measurement.
- With kiro-cli 3.x, the database that is read is **per identity**, not the legacy `~/.kiro/memories/memories.db`. On an identity that has already completed the one-time legacy import (`sync_state` is `{"legacyOnboarded":true}`), replacing the legacy file had no effect in the kiro-cli 3.4.0 test.
- To move memories into a pod: back up, snapshot the source, merge into the identity database, swap the file, start a new session. See [Procedure](#procedure-carry-memories-into-a-pod).
- Imported rows keep the `cloud_state` they had in the source (all `pending` in the test) and may later be synced to the account the agent runs under. Only carry memories you are willing to share with that identity. See [Cloud sync caution](#cloud-sync-caution).

## Where memory lives

| Engine | Database | Notes |
|---|---|---|
| Legacy (before v3) | `~/.kiro/memories/memories.db` | SQLite in WAL mode, so `memories.db-wal` and `memories.db-shm` may exist. |
| v3 (kiro-cli 3.x) | `~/.kiro/identities/<hash>/memories/memories.db` | One database per identity. This is the file that is read. |

**Measured.**

- On v3 the legacy file is imported **once**, when the identity directory is created. The identity database holds a `sync_state` document `{"legacyOnboarded":true}` to record that. In the 3.4.0 test, later changes to the legacy file were not read once that flag was set.
- `<hash>` is a 64-character hex directory name. It identifies the logged-in identity. Find it with `ls ~/.kiro/identities/`.
- In an openab-pty pod, `HOME` is `/workspace`, so the paths are `/workspace/.kiro/memories/memories.db` and `/workspace/.kiro/identities/<target-hash>/memories/memories.db`. The `openab-pty` and `openab` containers of a pod share `/workspace`.
- The agent processes ran as user `agent` with `HOME=/workspace` and no `XDG_*` or `KIRO_*` path overrides. The database files are owned `agent:agent`, mode `0600`.
- A search for `memories.db*` in the pod found only the legacy file, the backup copy made during the experiment, and the identity database. No other `memories.db*` file was found in the tested pod.
- Each new session logs `session.new.timing` with `identity` and `memory` phases. Memory is loaded when a session starts.

**Documented.** [Memory in Kiro CLI requires V3](https://kiro.dev/docs/cli/v3.md).

## Schema

**Measured** on kiro-cli 3.4.0. The DDL below is the output of `sqlite3 <db> ".schema"` on a legacy `memories.db` from a laptop. It contains no row data. The per-identity database on the pod was compared by column list only: it has the same 14 columns plus `content_version`. Its types, defaults, and trigger text were not dumped, so do not assume they match.

```sql
CREATE TABLE memories (
  id           TEXT NOT NULL PRIMARY KEY,
  memory_type  TEXT NOT NULL,
  scopes       TEXT NOT NULL,
  title        TEXT NOT NULL,
  summary      TEXT NOT NULL,
  content      TEXT NOT NULL,
  why          TEXT,
  how_to_apply TEXT,
  session_id   TEXT NOT NULL,
  metadata     TEXT,
  created_at   TEXT NOT NULL,
  updated_at   TEXT NOT NULL,
  cloud_state  TEXT NOT NULL DEFAULT 'pending'
               CHECK (cloud_state IN ('pending', 'confirmed', 'refused')),
  rev_number   INTEGER NOT NULL DEFAULT 1
);

CREATE TABLE memory_scopes (
  memory_id TEXT NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
  scope     TEXT NOT NULL,
  PRIMARY KEY (memory_id, scope)
);

CREATE INDEX idx_memory_scopes_scope ON memory_scopes (scope, memory_id);
CREATE INDEX idx_memories_recency    ON memories (created_at DESC, id ASC);

CREATE TABLE sync_state (id INTEGER PRIMARY KEY CHECK (id = 1), doc TEXT NOT NULL);

CREATE TRIGGER memories_content_revision
  AFTER UPDATE OF memory_type, scopes, title, summary, content, why, how_to_apply ON memories
  WHEN OLD.memory_type IS NOT NEW.memory_type OR OLD.scopes IS NOT NEW.scopes
    OR OLD.title IS NOT NEW.title OR OLD.summary IS NOT NEW.summary
    OR OLD.content IS NOT NEW.content OR OLD.why IS NOT NEW.why
    OR OLD.how_to_apply IS NOT NEW.how_to_apply
  BEGIN
    UPDATE memories SET rev_number = CASE
      WHEN typeof(OLD.rev_number) = 'integer'
       AND OLD.rev_number BETWEEN 1 AND 9223372036854775806
      THEN OLD.rev_number + 1 ELSE 0 END
    WHERE id = NEW.id;
  END;
```

### `memories`

| Column | Notes |
|---|---|
| `id` | UUID, primary key. No id collisions were seen between a laptop database and a pod database. |
| `memory_type` | `USER_PREFERENCE` or `SEMANTIC`. |
| `scopes` | Scope list as stored on the row (a JSON array such as `["Global"]`). |
| `title` | Short name. The CLI's `command=get` calls use the title. |
| `summary` | One-line description. |
| `content` | Full body. |
| `why` | Reason for the memory. |
| `how_to_apply` | When and how to apply it. |
| `session_id` | Session that created it. |
| `metadata` | Extra data. |
| `created_at`, `updated_at` | Timestamps (text). |
| `cloud_state` | `pending` (default), `confirmed`, or `refused`. |
| `rev_number` | Revision counter, default 1. The trigger below increments it. |
| `content_version` | Present in the identity database only. Rows imported from a legacy database get `NULL`. |

### `memory_scopes`

One row per memory and scope. `scope` is `Global` or a repository label. The primary key `(memory_id, scope)` is why `insert or ignore` also deduplicates scope rows. Deleting a memory cascades to its scope rows.

[Documented](https://kiro.dev/docs/memory/): a memory tied to one repository shows a scope such as `repo:github/<owner>/<repository>`. Global memories apply in every workspace.

### `sync_state`

At most one row (`id = 1`) holding a JSON document.

- Identity database: `{"legacyOnboarded":true}` after the legacy import.
- Legacy database from a laptop: `{}`.

### Trigger `memories_content_revision`

When any of `memory_type`, `scopes`, `title`, `summary`, `content`, `why`, or `how_to_apply` changes in an update, the trigger sets `rev_number` to the old value plus 1. If the old value is not an integer in range, it sets `rev_number` to 0. Updates to other columns, such as `cloud_state`, do not bump it. The trigger fires only on `UPDATE`, so rows added by `insert or ignore` keep their source `rev_number`.

### Legacy and identity differ

The known difference is the extra `content_version` column in the identity `memories` table. A trigger on the identity table was also recorded, but its text was not dumped, so other differences are possible. `memory_scopes` has the same columns in both. Because the column sets differ, use explicit column lists when copying rows between the two. `select *` fails on `memories`.

## Memory levels and settings

**Documented** ([Memory](https://kiro.dev/docs/memory/)).

IDE access levels:

| Level | Behavior |
|---|---|
| Use and create automatically | Uses memories, can change them, and creates and refines them automatically. |
| Use and create when asked | Uses and changes memories when asked. No automatic creation. |
| Use but don't create | Read-only. Never creates, updates, or deletes, even when asked. |
| Don't use | Does not use or change memories. The default. |

CLI (V3) access is set in `/memories` → `config`:

| Access | Behavior |
|---|---|
| `read & write` | Use memories and allow changes, subject to permissions. |
| `read only` | Use existing memories. No changes. |
| `off` | Do not use or change memories. |

- In kiro-cli 3.5.0 and later, **Automatic memory updates** is a separate checkbox under `read & write`. kiro-cli 3.4.0 showed four combined choices instead.
- A change of access level applies to new sessions.
- The Memory setting is a user setting. A value in workspace settings has no effect.
- IDE and CLI have separate Memory settings but share the stored memories.

**Measured.** On the pod, `kiro-cli settings list` showed `memory.mode = "read_write"` (global), `memory.reflection = true`, and `chat.agentEngine = "v3"`. The official docs name the CLI levels `read & write`, `read only`, and `off`. They do not name the `memory.mode` setting key or its values. We did not test the other values. If `memory.mode` is set to a level that does not use memories, imported memories are not read.

## Workspace trust and sub-agents

**Documented** ([Memory](https://kiro.dev/docs/memory/), [Workspace trust](https://kiro.dev/docs/permissions.md#workspace-trust)).

- In a workspace you have not trusted, Kiro cannot add, change, or delete memories from chat, even with `read & write`. It can still read them. Treat an untrusted workspace as read-only for memory.
- In kiro-cli 3.1.0 and later, a sub-agent can read the memories of the agent that dispatched it. It cannot add, change, or delete them.
- In the IDE, deleting from the memory list works even with "Use but don't create". In the CLI, deleting from the `/memories` list requires kiro-cli 2.34 or later.

Not tested here: how trust is decided inside an openab-pty pod.

## Inspecting memory

**Documented.** In a local V3 session, type `/memories` and select `list` to browse and preview memories. When Kiro reads a memory, chat shows a `Memory` entry with `command=get, title=<title>`.

**Measured.** The pod image has no `sqlite3`. To inspect a pod database, copy it out and open it with `sqlite3` elsewhere. See [Copying files out of a pod](#copying-files-out-of-a-pod).

## Cloud sync caution

**Measured.**

- The schema has `cloud_state` (`pending`, `confirmed`, `refused`), `rev_number`, and a `sync_state` document, so a cloud sync mechanism exists.
- In every database examined, all rows were `pending`, including the rows Kiro itself had created. Nothing was `confirmed`. We saw no evidence that anything was pulled from or pushed to a cloud, and nothing overwrote a swapped-in file. We found no documented sync setting in `kiro-cli settings list`.
- The merge SQL copies each source row's `cloud_state` unchanged. Here the source rows were all `pending`, so the imported rows were too. Kiro may later try to sync them under the identity the agent runs as.

What to do about it:

- Carry only memories you are willing to share with the pod's identity.
- For a shared agent, carry only `Global` preferences. Repository-scoped memories can contain project facts.
- Review titles and content before you merge. Memories can contain paths, names, and snippets from your own work.

## Procedure: carry memories into a pod

Placeholders: `<pod>`, `<namespace>`, `<container>` (the container that mounts `/workspace`), `<target-hash>` (the identity directory in the pod), `<source-hash>` (the identity directory on the machine that holds the memories to carry), `<ts>` (a timestamp).

The source and target identities may be the same or differ. In the measured test both machines used the same account and had the same hash. Find each with `ls ~/.kiro/identities/` on its own machine. If a machine lists several, the right one is the directory whose `memories/memories.db` has the memories you see in that agent (`/memories` → `list`).

The target is the **identity** database. Merge into it. Do not replace the legacy file.

### 1. Check that nothing holds the database open

Do the swap between sessions. There was no `sqlite3` in the pod, so use `/proc`:

```bash
kubectl exec -n <namespace> <pod> -c <container> -- sh -c \
  'ls -l /proc/*/fd 2>/dev/null | grep memories.db || echo "none open"'
```

`kiro-cli acp` processes were running during the test but did not hold the file open.

### 2. Back up the target

Fail closed: back up only when no WAL has pending writes, copy the backup off the pod, and compare hashes. Record `<target-hash>`.

```bash
kubectl exec -n <namespace> <pod> -c <container> -- sh -c '
  cd /workspace/.kiro/identities/<target-hash>/memories &&
  ls -l memories.db* &&
  if [ -s memories.db-wal ]; then echo "non-empty WAL: stop, do not use cp"; exit 1; fi &&
  cp -p memories.db memories.db.bak-<ts> &&
  sha256sum memories.db memories.db.bak-<ts>'

# off-pod copy of the untouched target, then compare with the hash above
kubectl cp <namespace>/<pod>:/workspace/.kiro/identities/<target-hash>/memories/memories.db.bak-<ts> \
  ./target-backup-<ts>.db -c <container>
sha256sum ./target-backup-<ts>.db
```

The off-pod copy `target-backup-<ts>.db` is also the merge base for step 4. Its hash must equal the in-pod hash of `memories.db` printed above.

If the WAL is non-empty or a process has the database open, stop. A plain `cp` is not safe then. See [WAL mode](#wal-mode-and-copying). The pod has no `sqlite3`, so take the copy only after the session that wrote the WAL has ended and the WAL is empty.

### 3. Snapshot the source

On the machine that holds the memories, take a consistent snapshot and check it:

```bash
sqlite3 ~/.kiro/identities/<source-hash>/memories/memories.db ".backup $PWD/source-snapshot.db"
sqlite3 "$PWD/source-snapshot.db" "PRAGMA integrity_check;"
```

Use the database your source kiro-cli actually reads: the identity database on v3, or `~/.kiro/memories/memories.db` on an older engine. The source is never modified.

### 4. Merge outside the pod

Use the verified off-pod copy from step 2 as the merge base (if it is gone, copy the target out again, [how](#copying-files-out-of-a-pod), and compare hashes). Merge locally. Use the absolute path of the snapshot from step 3 in `attach`, and check the result. Use explicit column lists, because the legacy and identity `memories` tables differ.

```bash
cp target-backup-<ts>.db merged.db
sqlite3 merged.db <<'SQL'
attach '/absolute/path/to/source-snapshot.db' as l;

insert or ignore into memories
  (id, memory_type, scopes, title, summary, content, why, how_to_apply,
   session_id, metadata, created_at, updated_at, cloud_state, rev_number)
select
   id, memory_type, scopes, title, summary, content, why, how_to_apply,
   session_id, metadata, created_at, updated_at, cloud_state, rev_number
from l.memories;

insert or ignore into memory_scopes (memory_id, scope)
select memory_id, scope from l.memory_scopes;
SQL
sqlite3 merged.db "PRAGMA integrity_check; select count(*) from memories; select count(*) from memory_scopes; select * from sync_state;"
```

- `insert or ignore` skips rows whose `id` already exists, so the pod's own memories stay.
- Confirm the column list against your database first with `.schema memories`. If your kiro-cli version has other columns, adjust the list.
- Leave `sync_state` alone. Do not copy the source `sync_state`. The identity database must keep `{"legacyOnboarded":true}`.
- To carry only `Global` preferences, select only memories whose scopes are exactly `Global`. A memory with `Global` plus a repository scope would otherwise get a `scopes` column that lists the repository while `memory_scopes` lists only `Global`. Check what you are about to carry first:

  ```sql
  select id, memory_type, scopes from l.memories
  where id in (select memory_id from l.memory_scopes where scope = 'Global');
  select memory_id, count(*) from l.memory_scopes group by memory_id having count(*) > 1;
  ```

  Then filter both inserts on the same set:

  ```sql
  create temp table carry as
    select m.id from l.memories m
    where m.memory_type = 'USER_PREFERENCE'
      and not exists (select 1 from l.memory_scopes s
                      where s.memory_id = m.id and s.scope <> 'Global')
      and exists (select 1 from l.memory_scopes s
                  where s.memory_id = m.id and s.scope = 'Global');

  insert or ignore into memories
    (id, memory_type, scopes, title, summary, content, why, how_to_apply,
     session_id, metadata, created_at, updated_at, cloud_state, rev_number)
  select
     id, memory_type, scopes, title, summary, content, why, how_to_apply,
     session_id, metadata, created_at, updated_at, cloud_state, rev_number
  from l.memories where id in (select id from carry);

  insert or ignore into memory_scopes (memory_id, scope)
  select memory_id, scope from l.memory_scopes where memory_id in (select id from carry);
  ```
- Expected counts: target rows plus source rows, minus overlaps. In the test there were no overlaps (4 + 219 = 223 in both tables).

### 5. Install the merged database

Just before the swap, repeat the checks from steps 1 and 2: no process holds the file open, and `sha256sum memories.db` still equals the hash of the copy you merged from. If it changed, a session wrote in between. Redo the merge from a fresh copy.

Copy the file into the pod under a temporary name **in the same directory**, then rename it. A rename inside one directory is atomic. A copy across directories is not.

```bash
# any copy method works; the test staged the file through a host with kubectl exec
kubectl cp merged.db <namespace>/<pod>:/workspace/.kiro/identities/<target-hash>/memories/memories.db.incoming -c <container>
kubectl exec -n <namespace> <pod> -c <container> -- sh -c '
  cd /workspace/.kiro/identities/<target-hash>/memories &&
  rm -f memories.db-wal memories.db-shm &&
  mv memories.db.incoming memories.db &&
  chown agent:agent memories.db &&
  chmod 600 memories.db &&
  sha256sum memories.db'
```

- Remove stale `-wal` and `-shm` files before the rename. A WAL left from the old database does not belong to the new file.
- Match the original owner and mode. In the tested pod that was `agent:agent`, `0600`. Check yours with `ls -l` before the swap. If your `kubectl cp` creates the file as another user, fix it with `chown`.
- Compare the in-pod `sha256sum` with `sha256sum merged.db` on your machine. A match proves the file arrived intact.

### 6. Start a new session and verify

Memory is read when a session starts, so an already running session does not see the change. Start a new session. In the test no pod restart was needed.

Ask the agent something only an imported memory can answer, for example "what do you remember about <topic from a memory you imported>?" or ask it to list its memories. In the CLI, `/memories` → `list` shows the count. The count should match the merged database.

Make sure `memory.mode` is not set to a level that skips memories, and that the session is in a workspace where reading is allowed.

### Rollback

Put the backup back under the same name and ownership:

```bash
kubectl exec -n <namespace> <pod> -c <container> -- sh -c '
  cd /workspace/.kiro/identities/<target-hash>/memories &&
  rm -f memories.db-wal memories.db-shm &&
  cp memories.db.bak-<ts> memories.db &&
  chown agent:agent memories.db &&
  chmod 600 memories.db'
```

Then start a new session. Keep the off-pod backup until you have verified the result.

## WAL mode and copying

The legacy database uses SQLite WAL mode, so recent writes can sit in `memories.db-wal` instead of `memories.db`.

- Do not copy a database that may be in use with plain `cp`. You can get a file that is missing recent writes or is inconsistent.
- Use `sqlite3 <db> ".backup <out>"`, then run `PRAGMA integrity_check;` on the copy.
- In the test, the pod databases had no `-wal`, or an empty one, so the main file was consistent and a plain `cp` and a `sha256` comparison were enough. Check that before you rely on it.

## Copying files out of a pod

**Measured.** There is no `sqlite3` in the pod, so inspecting a database means copying it out.

- A copy-out through `kubectl exec ... cat` was cut short by a timeout during the test, and the truncated copy could not be used for a row count.
- Always compare `sha256sum` on both sides. A truncated copy is not a valid database, and opening it can fail or show fewer rows.
- If a transfer is large or the link is unreliable, split the work: take the hash in the pod and compare it with the hash of the local copy, and retry on mismatch.

## Lessons from the first attempt

The first attempt replaced `/workspace/.kiro/memories/memories.db`, the legacy file, with a laptop snapshot of 219 memories. The swap succeeded: the hash matched, integrity was ok, and ownership and mode were correct. A new session still showed only the agent's own 4 memories.

Cause: kiro-cli 3.4.0 reads the per-identity database and only imports the legacy file once. The identity database's `sync_state` was already `{"legacyOnboarded":true}`, so the swapped file was never read. Memories are still in the file, but unused.

The second attempt merged into the identity database, kept the existing rows, and kept `sync_state` unchanged.

- After you carry memories, always verify in a **new session** that they are visible. A file hash that matches only proves the file moved.
- Find out which database your kiro-cli reads before you change anything. `find / -name 'memories.db*'` and the file modification times after a new session show it: the file Kiro writes to is the one in use.
- The first attempt also replaced the pod's own memories instead of merging them. Prefer `insert or ignore`.

## Not covered

- An official way to export or import memories. The docs describe none.
- The cloud sync protocol and when `pending` rows are sent.
- kiro-cli versions other than 3.4.0 for the schema, and other than 2.34, 3.1.0, and 3.5.0 as noted for the documented behavior.
