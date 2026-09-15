<script lang="ts">
  import { fileNotes, setFileNote, deleteFileNote } from '../lib/api';
  import type { FileNoteItem } from '../lib/types';
  import Spinner from './Spinner.svelte';

  interface Props {
    hash: string;
    /** Increment to trigger a re-fetch without changing the hash. */
    refreshTick?: number;
    onerror?: (message: string) => void;
  }
  let { hash, refreshTick = 0, onerror }: Props = $props();

  let notes = $state<FileNoteItem[]>([]);
  let loadVersion = 0;

  /** Key of the note currently being edited inline. */
  let editingKey = $state<string | null>(null);
  /** Draft body for the note being edited. */
  let editingBody = $state('');
  /** Key whose save tick is showing. */
  let savedKey = $state<string | null>(null);
  let savedTimer: ReturnType<typeof setTimeout> | null = null;

  /** The write in flight for a given note key. Keyed like Inspector's `inflight`
   *  (Inspector.svelte:60-70) so the guard and the spinner have one source of
   *  truth, and a second click on a busy row is a no-op rather than a duplicate
   *  write. */
  let rowBusy = $state<Record<string, 'saving' | 'deleting'>>({});

  /** Add-note form state. */
  let addFocused = $state(false);
  let newKey = $state('');
  let newBody = $state('');
  let addBusy = $state(false);

  $effect(() => {
    const h = hash;
    void refreshTick;
    const v = ++loadVersion;
    void fileNotes(h).then((result) => {
      if (v === loadVersion) {
        notes = result;
        editingKey = null;
        editingBody = '';
      }
    });
  });

  function report(e: unknown) {
    onerror?.(e instanceof Error ? e.message : String(e));
  }

  function startEdit(note: FileNoteItem) {
    editingKey = note.key;
    editingBody = note.body;
  }

  async function saveEdit(note: FileNoteItem) {
    if (editingKey !== note.key) return;
    if (rowBusy[note.key]) return;
    const body = editingBody;
    rowBusy[note.key] = 'saving';
    try {
      await setFileNote(hash, note.key, body);
      // Update local state immediately.
      notes = notes.map((n) => (n.key === note.key ? { ...n, body } : n));
      editingKey = null;
      showSaved(note.key);
    } catch (e) {
      report(e);
    } finally {
      delete rowBusy[note.key];
    }
  }

  async function deleteNote(key: string) {
    if (rowBusy[key]) return;
    rowBusy[key] = 'deleting';
    try {
      await deleteFileNote(hash, key);
      notes = notes.filter((n) => n.key !== key);
    } catch (e) {
      report(e);
    } finally {
      delete rowBusy[key];
    }
  }

  function showSaved(key: string) {
    savedKey = key;
    if (savedTimer !== null) clearTimeout(savedTimer);
    savedTimer = setTimeout(() => {
      savedKey = null;
    }, 2000);
  }

  async function addNote() {
    const key = newKey.trim();
    const body = newBody.trim();
    if (!key || !body) return;
    addBusy = true;
    try {
      await setFileNote(hash, key, body);
      // Reload to get the canonical list including the new note.
      const fresh = await fileNotes(hash);
      notes = fresh;
      newKey = '';
      newBody = '';
      addFocused = false;
      showSaved(key);
    } catch (e) {
      report(e);
    } finally {
      addBusy = false;
    }
  }

  function onAddKeydown(e: KeyboardEvent) {
    if (e.key === 'Escape') {
      addFocused = false;
      newKey = '';
      newBody = '';
    }
  }
</script>

{#if notes.length > 0 || addFocused}
  <div class="notes-section">
    <h3 class="section-label">NOTES</h3>

    {#each notes as note (note.key)}
      <div class="note-entry">
        <div class="note-head">
          <span class="note-key">{note.key.toUpperCase()}</span>
          {#if note.origin}
            <span class="chip origin">{note.origin}</span>
          {/if}
          {#if rowBusy[note.key]}
            <span class="row-busy" role="status">
              <Spinner size={12} />
              <span class="sr">{rowBusy[note.key] === 'deleting' ? 'deleting' : 'saving'} note {note.key}</span>
            </span>
          {:else if savedKey === note.key}
            <span class="saved-tick" aria-live="polite">saved</span>
          {/if}
          <button
            class="note-action"
            aria-label="Edit note {note.key}"
            aria-disabled={!!rowBusy[note.key]}
            onclick={() => { if (!rowBusy[note.key]) startEdit(note); }}
          >edit</button>
          <button
            class="note-action danger"
            aria-label="Delete note {note.key}"
            aria-disabled={!!rowBusy[note.key]}
            onclick={() => deleteNote(note.key)}
          >delete</button>
        </div>
        {#if editingKey === note.key}
          <!-- Inline edit mode -->
          <!-- svelte-ignore a11y_autofocus -->
          <textarea
            class="note-body editable"
            bind:value={editingBody}
            autofocus
            rows={4}
            aria-label="Edit body of note {note.key}"
            onblur={() => saveEdit(note)}
            onkeydown={(e) => {
              if (e.key === 'Escape') { editingKey = null; }
              if (e.key === 'Enter' && (e.ctrlKey || e.metaKey)) { saveEdit(note); }
            }}
          ></textarea>
          <p class="edit-hint">Ctrl+Enter or click away to save · Esc to cancel</p>
        {:else}
          <p class="note-body">{note.body}</p>
        {/if}
      </div>
    {/each}
  </div>
{/if}

<!-- Add-note affordance: shown when focused, or as a quiet trigger otherwise. -->
<div class="add-note" class:focused={addFocused}>
  {#if addFocused}
    <form
      onsubmit={(e) => { e.preventDefault(); addNote(); }}
      aria-label="Add note"
    >
      <input
        class="add-key"
        bind:value={newKey}
        placeholder="note name (e.g. ocr)"
        aria-label="Note key"
        disabled={addBusy}
        onkeydown={onAddKeydown}
      />
      <textarea
        class="add-body"
        bind:value={newBody}
        placeholder="note body…"
        rows={3}
        aria-label="Note body"
        disabled={addBusy}
        onkeydown={onAddKeydown}
      ></textarea>
      <div class="add-actions">
        <button type="submit" class="btn-save" disabled={addBusy || !newKey.trim() || !newBody.trim()}>
          {addBusy ? 'saving…' : 'Save note'}
        </button>
        <button type="button" class="btn-cancel" onclick={() => { addFocused = false; newKey = ''; newBody = ''; }}>
          Cancel
        </button>
      </div>
    </form>
  {:else}
    <button class="add-trigger" onclick={() => { addFocused = true; }} aria-label="Add note">
      <span class="plus">+</span> add note…
    </button>
  {/if}
</div>

<style>
  .notes-section {
    margin-top: 10px;
  }
  .section-label {
    font: 600 10px/1 var(--mono);
    letter-spacing: 0.1em;
    text-transform: uppercase;
    color: var(--text-faint);
    margin: 18px 0 10px;
    font-weight: 600;
  }
  .note-entry {
    background: var(--ink-900);
    border: 1px solid var(--line);
    border-radius: 6px;
    padding: 8px 10px;
    margin-bottom: 6px;
  }
  .note-head {
    display: flex;
    align-items: center;
    gap: 6px;
    margin-bottom: 4px;
  }
  .note-key {
    flex: none;
    font: 600 10px/1 var(--mono);
    letter-spacing: 0.1em;
    color: var(--text-faint);
  }
  .chip {
    flex: none;
    font: 600 10px/1 var(--mono);
    letter-spacing: 0.05em;
    padding: 2px 5px;
    border-radius: 4px;
    background: var(--raise);
    color: var(--text-mute);
  }
  .saved-tick {
    flex: none;
    font: 500 10px/1 var(--mono);
    color: var(--ok);
  }
  .row-busy {
    flex: none;
    display: inline-flex;
    align-items: center;
  }
  .sr {
    position: absolute;
    width: 1px;
    height: 1px;
    overflow: hidden;
    clip-path: inset(50%);
    white-space: nowrap;
  }
  .note-action {
    flex: none;
    background: transparent;
    border: 0;
    padding: 0;
    color: var(--text-faint);
    font: 500 10px/1 var(--mono);
    cursor: pointer;
    transition: color 0.15s;
  }
  /* Push the first action (edit) to the right edge; later actions sit tight. */
  .note-action:first-of-type {
    margin-left: auto;
  }
  .note-action:hover {
    color: var(--accent);
  }
  .note-action.danger:hover {
    color: var(--cat-rose);
  }
  .note-action:focus-visible {
    outline: 1px solid var(--accent);
    outline-offset: 2px;
  }
  .note-action[aria-disabled='true'] {
    opacity: 0.5;
    cursor: default;
  }
  /* Same specificity as .note-action:hover / .note-action.danger:hover above,
     so this must come after both to win the cascade and keep a busy action
     from lighting up on hover. */
  .note-action[aria-disabled='true']:hover {
    color: var(--text-faint);
  }
  .note-body {
    font: 500 11.5px/1.4 var(--mono);
    color: var(--text);
    margin: 0;
    white-space: pre-wrap;
    word-break: break-word;
  }
  .note-body.editable {
    display: block;
    width: 100%;
    box-sizing: border-box;
    background: var(--ink-900);
    border: 1px solid var(--line-soft);
    border-radius: 6px;
    padding: 6px 8px;
    color: var(--text);
    font: 500 11.5px/1.4 var(--mono);
    resize: vertical;
    outline: none;
    margin-top: 2px;
  }
  .note-body.editable:focus {
    border-color: var(--accent);
  }
  .edit-hint {
    margin: 3px 0 0;
    font: 500 10px/1.3 var(--mono);
    color: var(--text-faint);
  }

  /* Add-note affordance */
  .add-note {
    margin-top: 8px;
  }
  .add-trigger {
    display: flex;
    align-items: center;
    gap: 5px;
    background: var(--ink-900);
    border: 1px dashed var(--field-dashed);
    border-radius: 6px;
    width: 100%;
    padding: 6px 10px;
    color: var(--text-mute);
    font: 500 11.5px/1.4 var(--mono);
    cursor: pointer;
    text-align: left;
    transition: border-color 0.15s, color 0.15s;
  }
  .add-trigger:hover,
  .add-trigger:focus-visible {
    border-color: var(--accent);
    color: var(--text);
  }
  .add-trigger:focus-visible {
    outline: none;
  }
  .plus {
    color: var(--accent);
    font-size: 14px;
  }
  .add-note form {
    display: flex;
    flex-direction: column;
    gap: 6px;
    background: var(--ink-900);
    border: 1px solid var(--accent);
    border-radius: 6px;
    padding: 8px 10px;
  }
  .add-key {
    background: transparent;
    border: 0;
    border-bottom: 1px solid var(--line-soft);
    padding: 3px 0;
    color: var(--text);
    font: 600 10px/1.4 var(--mono);
    letter-spacing: 0.08em;
    outline: none;
    text-transform: uppercase;
  }
  .add-key:focus {
    border-bottom-color: var(--accent);
  }
  .add-key::placeholder {
    color: var(--text-faint);
    text-transform: none;
    letter-spacing: 0;
  }
  .add-body {
    background: transparent;
    border: 1px solid var(--line-soft);
    border-radius: 4px;
    padding: 6px 8px;
    color: var(--text);
    font: 500 11.5px/1.4 var(--mono);
    resize: vertical;
    outline: none;
  }
  .add-body:focus {
    border-color: var(--accent);
  }
  .add-body::placeholder {
    color: var(--text-faint);
  }
  .add-actions {
    display: flex;
    gap: 8px;
    justify-content: flex-end;
  }
  .btn-save {
    background: var(--accent);
    border: 0;
    border-radius: 6px;
    padding: 4px 10px;
    color: var(--on-accent);
    font: 600 10px/1.4 var(--mono);
    cursor: pointer;
    transition: opacity 0.15s;
  }
  .btn-save:disabled {
    opacity: 0.4;
    cursor: default;
  }
  .btn-cancel {
    background: transparent;
    border: 0;
    padding: 4px 8px;
    color: var(--text-faint);
    font: 500 10px/1.4 var(--mono);
    cursor: pointer;
    transition: color 0.15s;
  }
  .btn-cancel:hover {
    color: var(--text-dim);
  }

  @media (prefers-reduced-motion: reduce) {
    .add-trigger,
    .note-action,
    .btn-save,
    .btn-cancel {
      transition: none;
    }
  }
</style>
