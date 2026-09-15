<script lang="ts">
  import PushDialog from './PushDialog.svelte';

  let { wholeLibrary = false }: { wholeLibrary?: boolean } = $props();
  let targets = $state<string[] | null>(['aa', 'bb']);
</script>

{#if targets}
  {@const hashes = targets}
  <PushDialog
    hashes={wholeLibrary ? [] : hashes}
    repos={['ptr']}
    {wholeLibrary}
    onclose={() => (targets = null)}
  />
{/if}
