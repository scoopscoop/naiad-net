<script lang="ts">
  import type { NamespaceSuggestion } from '../../lib/types';
  import RailRow from './RailRow.svelte';
  import SectionHeader from './SectionHeader.svelte';

  interface Props {
    activeQuery: string;
    onrun: (query: string) => void;
    namespaces: NamespaceSuggestion[];
    collapsed: boolean;
    ontoggle: () => void;
    loading?: boolean;
  }
  let { activeQuery, onrun, namespaces, collapsed, ontoggle, loading = false }: Props = $props();

  const CAT_VARS = ['--cat-rose', '--cat-sage', '--cat-peri', '--cat-butter', '--cat-lilac', '--cat-sky'];
  function dot(i: number): string {
    return `var(${CAT_VARS[i % CAT_VARS.length]})`;
  }
</script>

<SectionHeader label="NAMESPACES" {collapsed} {ontoggle} />

{#if !collapsed}
  {#if namespaces.length === 0 && loading}
    <p class="loading-line" role="status">Loading namespaces…</p>
  {/if}
  {#each namespaces as ns, i (ns.namespace)}
    <RailRow
      dotColor={dot(i)}
      label={ns.namespace}
      count={ns.tag_count}
      active={activeQuery === `${ns.namespace}:*`}
      onclick={() => onrun(`${ns.namespace}:*`)}
    />
  {/each}
{/if}

<style>
  .loading-line {
    margin: 0 6px;
    font: 500 11.5px/1.5 var(--mono);
    color: var(--text-mute);
  }
</style>
