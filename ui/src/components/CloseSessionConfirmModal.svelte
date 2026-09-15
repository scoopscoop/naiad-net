<script lang="ts">
  import { onMount, onDestroy } from 'svelte';
  import { trapFocus } from '../lib/focus-trap';
  import { modalLayer } from '../lib/modal-stack.svelte';

  interface Props {
    onconfirm: () => void;
    oncancel: () => void;
  }
  let { onconfirm, oncancel }: Props = $props();

  let cancelEl = $state<HTMLButtonElement | undefined>();
  let confirmEl = $state<HTMLButtonElement | undefined>();
  let previousFocus: HTMLElement | null = null;

  onMount(() => {
    const active = document.activeElement as HTMLElement | null;
    previousFocus = active !== document.body ? active : null;
    // Default focus on Cancel (safe action) so accidental Enter keeps the tab.
    cancelEl?.focus();
  });

  onDestroy(() => {
    if (previousFocus && document.contains(previousFocus)) {
      previousFocus.focus();
    }
  });
</script>

<!-- Backdrop: click cancels -->
<button
  class="backdrop"
  onclick={oncancel}
  aria-label="Keep tab open"
  tabindex="-1"
></button>

<div
  class="modal"
  role="dialog"
  aria-modal="true"
  aria-labelledby="close-confirm-title"
  aria-describedby="close-confirm-body"
  tabindex="-1"
  use:trapFocus
  use:modalLayer={'close-tab-confirm'}
  onkeydown={(e) => {
    if (e.key === 'Escape') {
      e.preventDefault();
      e.stopPropagation();
      oncancel();
    } else if (e.key === 'Enter') {
      // Enter confirms (closes the tab) when the confirm button is focused;
      // cancel button's Enter is handled natively by the button.
      if (document.activeElement === confirmEl) {
        e.preventDefault();
        e.stopPropagation();
        onconfirm();
      }
    }
  }}
  onclick={(e) => e.stopPropagation()}
>
  <!-- "Tab" throughout (not "session") — it's what the user sees; the title
       used to say "session" while the buttons said "tab" (copy audit, 2026-09). -->
  <h2 class="title" id="close-confirm-title">Close this tab?</h2>

  <p class="body-copy" id="close-confirm-body">
    This tab has unsaved curation. Closing it will discard all proposals that
    have not been applied yet.
  </p>

  <div class="actions">
    <button class="btn-cancel" bind:this={cancelEl} onclick={oncancel}>Keep open</button>
    <button class="btn-confirm" bind:this={confirmEl} onclick={onconfirm}>Close tab</button>
  </div>
</div>

<style>
  .backdrop {
    position: fixed;
    inset: 0;
    z-index: 59;
    border: 0;
    padding: 0;
    background: var(--overlay-backdrop);
    cursor: default;
  }
  .modal {
    position: fixed;
    z-index: 60;
    top: 50%;
    left: 50%;
    transform: translate(-50%, -50%);
    width: min(440px, 94vw);
    padding: 20px;
    background: var(--ink-800);
    border: 1px solid var(--line);
    border-radius: 11px;
    box-shadow: var(--shadow-modal);
    display: flex;
    flex-direction: column;
    gap: 14px;
    outline: none;
  }
  .title {
    margin: 0;
    font: 600 14px/1 var(--mono);
    color: var(--text);
  }
  .body-copy {
    margin: 0;
    font: 500 11.5px/1.5 var(--mono);
    color: var(--text-mute);
  }
  .actions {
    display: flex;
    justify-content: flex-end;
    gap: 8px;
    margin-top: 2px;
  }
  /* Safe action: keep the tab */
  .btn-cancel {
    height: 32px;
    padding: 0 14px;
    background: var(--ink-900);
    border: 1px solid var(--line-soft);
    border-radius: 8px;
    color: var(--accent);
    font: 600 12px/1 var(--mono);
    cursor: pointer;
    transition: border-color 0.15s;
  }
  .btn-cancel:hover { border-color: var(--accent); }
  .btn-cancel:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
  /* Destructive action: discard and close */
  .btn-confirm {
    height: 32px;
    padding: 0 14px;
    background: var(--ink-900);
    border: 1px solid var(--err-line);
    border-radius: 8px;
    color: var(--warn);
    font: 600 12px/1 var(--mono);
    cursor: pointer;
    transition: border-color 0.15s;
  }
  .btn-confirm:hover { border-color: var(--warn); }
  .btn-confirm:focus-visible { outline: 2px solid var(--warn); outline-offset: 2px; }
</style>
