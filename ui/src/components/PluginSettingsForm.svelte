<script lang="ts">
  import { pluginConfig, setPluginConfig } from '../lib/api';
  import { classifyPluginSaveFailure } from '../lib/plugin-save-failure';
  import type { PluginSettingDto, PluginConfigResponse } from '../lib/types';
  import Spinner from './Spinner.svelte';

  let {
    pluginId,
    pluginState,
    onsaved,
    onreload,
  }: {
    pluginId: string;
    /** The plugin's current spawn state, so a save on a broken plugin can
     *  explain that the fix only takes effect on the next spawn (A1). */
    pluginState?: string;
    onsaved?: () => void;
    /** Re-spawn hook (PluginList.doReload) surfaced on the recovery note so a
     *  user who just supplied a missing setting can re-spawn without hunting for
     *  the Reload button up in the list header. */
    onreload?: () => void;
  } = $props();

  // A1: true when the plugin is currently in a broken spawn state. A successful
  // config save does NOT re-spawn the process, so without this the card stays
  // red and the user concludes the fix "didn't take". We surface an explicit
  // "saved — reload to re-spawn" recovery note in that case.
  const isBroken = $derived(pluginState === 'failed' || pluginState === 'quarantined');
  // Set once any row saves successfully while the plugin is broken; drives the
  // recovery note. Cleared when the plugin id changes (see the load $effect).
  let savedWhileBroken = $state(false);

  let config = $state<PluginConfigResponse | null>(null);
  let fetchError = $state<string | null>(null);
  let drafts = $state<Record<string, string>>({});
  let rowErrors = $state<Record<string, string>>({});
  let rowSaving = $state<Record<string, boolean>>({});
  // Per-row "saved" flag: set on a successful save so a bool/enum write (which
  // gives no other visible feedback) is confirmed. Cleared implicitly at render
  // once the row is edited again (see the `&& !isDirty` guard on the marker).
  let rowSaved = $state<Record<string, boolean>>({});

  // Monotonic epoch: incremented on every pluginId change so any in-flight
  // async response for the OLD plugin id can detect it is stale and bail out.
  let epoch = 0;

  // #310: monotonic sequence over config READS (the mount load and every
  // post-save refresh), so a slow response cannot undo what a newer one already
  // applied. Two refreshes for different keys can be in flight at once: if the
  // earlier one lands last, it carries the pre-save `value` of the row the
  // newer one just confirmed, and that row silently flips back to dirty with
  // its "saved" marker gone. Reset alongside the epoch.
  let readSeq = 0;
  let appliedRead = 0;

  $effect(() => {
    // Capture id and generation synchronously so the async callbacks can
    // compare against the current epoch even after awaits.
    const id = pluginId;
    const gen = ++epoch;
    config = null;
    fetchError = null;
    drafts = {};
    rowErrors = {};
    rowSaving = {};
    rowSaved = {};
    savedWhileBroken = false;
    readSeq = 0;
    appliedRead = 0;
    void loadConfig(id, gen);
  });

  async function loadConfig(id: string, gen: number) {
    const seq = ++readSeq;
    try {
      const res = await pluginConfig(id);
      if (gen !== epoch) return; // stale — a newer pluginId won the race
      if (seq <= appliedRead) return; // superseded by a newer read
      appliedRead = seq;
      config = res;
      const next: Record<string, string> = {};
      for (const s of res.settings) {
        next[s.key] = s.value ?? '';
      }
      drafts = next;
    } catch (e) {
      console.warn('pluginConfig failed', e);
      if (gen === epoch) fetchError = "Couldn't load this plugin's settings. Check the daemon is running, then try again.";
    }
  }

  // After a successful save: refresh config but only reseed the saved key's
  // draft.  Failures here are non-fatal — keep the rendered rows intact and do
  // NOT set fetchError.  Stale responses (pluginId changed) are silently dropped.
  //
  // `submitted` is the exact draft the POST carried. The inputs stay editable
  // while a save is in flight, so by the time this lands the user may already
  // have typed something newer into the same field — reseeding unconditionally
  // threw that edit away (#310). The reseed is therefore conditional on the
  // draft still being what was sent.
  async function refreshAfterSave(id: string, gen: number, savedKey: string, submitted: string) {
    const seq = ++readSeq;
    try {
      const res = await pluginConfig(id);
      if (gen !== epoch) return; // stale
      // Only the freshest read may replace the whole config; an older one holds
      // pre-save values for every OTHER row.
      if (seq > appliedRead) {
        appliedRead = seq;
        config = res;
      }
      // The saved key is exempt from that ordering: this read was issued after
      // its own POST returned, so its value for `savedKey` is canonical however
      // late the response arrives.
      const saved = res.settings.find((s) => s.key === savedKey);
      if (saved && drafts[savedKey] === submitted) {
        drafts[savedKey] = saved.value ?? '';
      }
    } catch {
      // Non-fatal: keep current rows/drafts, no fetchError.
    }
  }

  function isDirty(s: PluginSettingDto): boolean {
    return drafts[s.key] !== (s.value ?? '');
  }

  // A8: client-side range check for `int` settings. The manifest ships min/max
  // bounds in the DTO, so an out-of-range value can be caught before the
  // setPluginConfig round-trip. The server stays authoritative — this only gives
  // early feedback and blocks Save on a value that is certain to be rejected.
  // An empty draft means "unset" (server decides), so it is never a range error.
  function rangeError(s: PluginSettingDto): string | null {
    if (s.type !== 'int') return null;
    const raw = drafts[s.key];
    if (raw == null || raw.trim() === '') return null;
    const n = Number(raw);
    if (!Number.isInteger(n)) return 'Must be a whole number';
    if (s.min != null && n < s.min) return `Must be at least ${s.min}`;
    if (s.max != null && n > s.max) return `Must be at most ${s.max}`;
    return null;
  }

  async function save(s: PluginSettingDto) {
    // Capture id and epoch before any await so both the POST and the re-fetch
    // use the same plugin id and can detect a mid-save pluginId change.
    const id = pluginId;
    const gen = epoch;
    // #310: the value that is actually being written, captured before any
    // await. Both the POST body and the post-refresh "has the user moved on?"
    // comparison read this one snapshot, so they can never disagree.
    const submitted = drafts[s.key];
    rowErrors[s.key] = '';
    rowSaved[s.key] = false;
    rowSaving[s.key] = true;
    try {
      await setPluginConfig(id, s.key, submitted);
      if (gen !== epoch) return; // pluginId changed while POST was in flight
      await refreshAfterSave(id, gen, s.key, submitted);
      rowSaved[s.key] = true;
      if (isBroken) savedWhileBroken = true;
      onsaved?.();
    } catch (e) {
      console.warn(`setPluginConfig failed for ${s.key}`, e);
      // #312: a dead daemon, a keyring fault and a rejected value are three
      // different events. The draft is deliberately left untouched so the row
      // stays dirty and Save stays live for a retry.
      if (gen === epoch) rowErrors[s.key] = classifyPluginSaveFailure(e, s.secret).message;
    } finally {
      if (gen === epoch) rowSaving[s.key] = false;
    }
  }
</script>

{#if fetchError}
  <p class="import-error">{fetchError}</p>
{:else if config == null}
  <p class="loading-line" role="status">
    <Spinner />
    <span>Loading settings…</span>
  </p>
{:else if config}
  {#if savedWhileBroken && isBroken}
    <!-- A1: a config save does not re-spawn the process, so a broken plugin
         stays red until the next spawn. Without this note the user reads the
         still-red state as "my fix didn't take".
         B15: gate on the LIVE `isBroken`, not just the `savedWhileBroken` latch.
         Once the plugin actually re-spawns healthy (e.g. after the inline Reload
         succeeds, or an unrelated respawn), `pluginState` flips to a live state
         but the latch stays set — leaving the note contradicting itself
         ("currently live … keeps its old state until it re-spawns"). Hiding it
         the moment the plugin is no longer broken keeps the note truthful: its
         whole purpose is "you saved but it's still red", which no longer holds. -->
    <div class="recovery-note" role="status">
      <span
        >Saved — this plugin is currently <strong>{pluginState}</strong> and keeps
        its old state until it re-spawns. Reload to apply the new settings.</span
      >
      {#if onreload}
        <button class="action-btn" onclick={() => onreload?.()}>Reload</button>
      {/if}
    </div>
  {/if}
  {#if config.settings.length === 0}
    <p class="meta-caption">This plugin has no configurable settings.</p>
  {:else}
    {#each config.settings as s (s.key)}
      <div class="setting-row">
        <div class="setting-control-row">
          {#if s.type === 'bool'}
            <input
              type="checkbox"
              id={`setting-${s.key}`}
              aria-label={s.key}
              checked={drafts[s.key] === 'true'}
              onchange={(e) => {
                drafts[s.key] = (e.currentTarget as HTMLInputElement).checked ? 'true' : 'false';
              }}
            />
          {:else if s.type === 'int'}
            <input
              type="number"
              class="text-input"
              id={`setting-${s.key}`}
              aria-label={s.key}
              value={drafts[s.key]}
              min={s.min != null ? s.min : undefined}
              max={s.max != null ? s.max : undefined}
              aria-invalid={rangeError(s) != null}
              oninput={(e) => {
                drafts[s.key] = (e.currentTarget as HTMLInputElement).value;
              }}
            />
          {:else if s.type === 'enum'}
            <select
              id={`setting-${s.key}`}
              aria-label={s.key}
              bind:value={drafts[s.key]}
            >
              {#each s.values ?? [] as v}
                <option value={v}>{v}</option>
              {/each}
            </select>
          {:else}
            <input
              type="text"
              class="text-input"
              id={`setting-${s.key}`}
              aria-label={s.key}
              bind:value={drafts[s.key]}
            />
          {/if}

          <span class="markers">
            {#if s.secret}<span class="marker mute">secret</span>{/if}
            {#if s.runtime}<span class="marker mute">runtime</span>{/if}
            {#if s.required && s.value == null}<span class="marker warn">required</span>{/if}
            {#if s.is_default && !(s.required && s.value == null)}<span class="marker mute">default</span>{/if}
            {#if rowSaved[s.key] && !isDirty(s)}<span class="marker ok" role="status">saved</span>{/if}
          </span>

          <button
            class="action-btn"
            disabled={!isDirty(s) || !!rowSaving[s.key] || rangeError(s) != null}
            onclick={() => save(s)}
          >{rowSaving[s.key] ? 'Saving…' : 'Save'}</button>
        </div>

        {#if s.description}
          <p class="setting-desc">{s.description}</p>
        {/if}

        {#if rangeError(s)}
          <p class="range-hint" role="status">{rangeError(s)}</p>
        {/if}

        {#if rowErrors[s.key]}
          <p class="import-error">{rowErrors[s.key]}</p>
        {/if}
      </div>
    {/each}
  {/if}
{/if}

<style>
  .setting-row {
    display: flex;
    flex-direction: column;
    gap: 4px;
    padding: 8px 0;
    border-bottom: 1px solid var(--line);
  }

  .setting-row:last-child {
    border-bottom: none;
  }

  .setting-control-row {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
  }

  .text-input {
    flex: 1;
    min-width: 0;
    max-width: 200px;
    height: 30px;
    padding: 0 10px;
    border: 1px solid var(--line-soft);
    border-radius: 8px;
    background: var(--ink-900);
    color: var(--text);
    font: 12px/1 var(--mono);
    outline: none;
  }

  .text-input:focus {
    border-color: var(--accent);
  }

  /* A8: an out-of-range int draft is flagged before the server round-trip. */
  .text-input[aria-invalid='true'] {
    border-color: var(--warn);
  }

  .text-input::placeholder {
    color: var(--text-mute);
  }

  select {
    flex: 1;
    min-width: 0;
    max-width: 200px;
    height: 30px;
    padding: 0 10px;
    border: 1px solid var(--line-soft);
    border-radius: 8px;
    background: var(--ink-900);
    color: var(--text);
    font: 12px/1 var(--mono);
    outline: none;
    cursor: pointer;
  }

  select:focus {
    border-color: var(--accent);
  }

  input[type='checkbox'] {
    width: 14px;
    height: 14px;
    accent-color: var(--accent);
    cursor: pointer;
  }

  .action-btn {
    height: 30px;
    padding: 0 12px;
    border: 1px solid var(--line-soft);
    border-radius: 8px;
    background: var(--ink-900);
    color: var(--accent);
    font: 600 11px/1 var(--mono);
    cursor: pointer;
    flex-shrink: 0;
  }

  .action-btn:hover:not(:disabled) {
    border-color: var(--accent);
  }

  .action-btn:disabled {
    opacity: 0.5;
    cursor: default;
  }

  .markers {
    display: flex;
    gap: 4px;
    align-items: center;
  }

  .marker {
    font: 500 10px/1 var(--mono);
    padding: 2px 5px;
    border-radius: 4px;
    border: 1px solid var(--line);
  }

  .marker.mute {
    color: var(--text-mute);
    background: transparent;
  }

  .marker.warn {
    color: var(--warn);
    background: transparent;
    border-color: var(--warn);
  }

  .marker.ok {
    color: var(--accent);
    background: transparent;
    border-color: var(--accent);
  }

  .loading-line {
    display: flex;
    align-items: center;
    gap: 8px;
    margin: 0;
    padding: 8px 0;
    font: 500 11.5px/1.5 var(--mono);
    color: var(--text-mute);
  }

  .setting-desc {
    margin: 0;
    font: 500 11px/1.4 var(--mono);
    color: var(--text-mute);
  }

  .recovery-note {
    display: flex;
    align-items: center;
    gap: 10px;
    flex-wrap: wrap;
    margin: 0 0 6px;
    padding: 8px 10px;
    border: 1px solid var(--line-soft);
    border-radius: 8px;
    background: var(--ink-900);
    font: 500 11.5px/1.5 var(--mono);
    color: var(--text-mute);
  }

  .recovery-note strong {
    font-weight: 600;
    color: var(--warn);
  }

  .range-hint {
    margin: 0;
    font: 500 11.5px/1.5 var(--mono);
    color: var(--warn);
  }

  .import-error {
    margin: 0;
    font: 500 11.5px/1.5 var(--mono);
    color: var(--err);
  }

  .meta-caption {
    margin: 0;
    font: 500 11.5px/1.5 var(--mono);
    color: var(--text-faint);
  }
</style>
