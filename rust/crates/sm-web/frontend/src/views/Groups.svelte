<script lang="ts">
  import type { Bot, Group } from '../lib/types'
  import { act, app, bots } from '../lib/store.svelte'
  import { toneOfLabel } from '../lib/util'
  import Modal from '../ui/Modal.svelte'
  import Icon from '../ui/Icon.svelte'

  // A group ties the same person's rooms on several sites together: the
  // first member that is live gets recorded.
  let creating = $state(false)
  let newName = $state('')
  let picked = $state<Bot[]>([])
  let addTo = $state<string | null>(null)
  let query = $state('')
  let filter = $state('')

  const groups = $derived(app.groups.filter((g) => !filter || g.name.toLowerCase().includes(filter.toLowerCase()) || g.members.some((m) => m.username.toLowerCase().includes(filter.toLowerCase()))))

  const matches = $derived.by(() => {
    app.rev
    const q = query.trim().toLowerCase()
    if (!q) return []
    const taken = new Set<string>()
    if (addTo) for (const m of app.groups.find((g) => g.name === addTo)?.members ?? []) taken.add(`${m.username}_${m.site}`)
    for (const b of picked) taken.add(b.id)
    const out: Bot[] = []
    for (const b of bots.values()) {
      if (taken.has(b.id)) continue
      if (`${b.username} ${b.siteSlug}`.toLowerCase().includes(q)) out.push(b)
      if (out.length >= 8) break
    }
    return out
  })

  const enc = encodeURIComponent
  const statusOf = (g: Group, i: number) => g.state.pairings?.[i]?.status ?? ''

  async function create(e: Event) {
    e.preventDefault()
    const name = newName.trim()
    if (!name) return
    const r = await act('/groups', 'POST', { name, members: picked.map((b) => ({ site: b.siteSlug, username: b.username })) })
    if (r) {
      creating = false
      newName = ''
      picked = []
      query = ''
    }
  }

  async function addMember(b: Bot) {
    if (!addTo) return
    await act(`/groups/${enc(addTo)}/members`, 'POST', { site: b.siteSlug, username: b.username })
    query = ''
  }

  const removeMember = (g: Group, m: { site: string; username: string }) =>
    act(`/groups/${enc(g.name)}/members?site=${enc(m.site)}&username=${enc(m.username)}`, 'DELETE', { site: m.site, username: m.username })

  async function remove(g: Group) {
    if (confirm(`Delete group "${g.name}"? Its models stay in the list.`)) await act(`/groups/${enc(g.name)}`, 'DELETE')
  }
</script>

{#snippet picker(onpick: (b: Bot) => void)}
  <label class="field">
    Find a model
    <input type="search" bind:value={query} placeholder="username or site" autocomplete="off" />
  </label>
  <div class="matches">
    {#each matches as b (b.id)}
      <button class="ghost m" onclick={() => onpick(b)}><Icon name="plus" size={14} /> {b.username} <span class="muted">[{b.siteSlug}]</span></button>
    {:else}
      {#if query.trim()}<div class="muted small">No model matches.</div>{/if}
    {/each}
  </div>
{/snippet}

<div class="page">
  <div class="inner">
    <div class="row wrap">
      <h1>Groups</h1>
      <span class="muted">{app.groups.length}</span>
      <span class="grow"></span>
      <input class="filter" type="search" placeholder="Filter groups" bind:value={filter} />
      <button class="primary" onclick={() => (creating = true)}><Icon name="plus" size={16} /> New group</button>
    </div>

    {#if !app.groups.length}
      <div class="card empty">
        <div>No groups yet.</div>
        <div class="small">Put the same person's rooms on different sites in one group; the first one that goes live is recorded.</div>
      </div>
    {/if}

    <div class="grid">
      {#each groups as g (g.name)}
        <div class="card g">
          <div class="row">
            <h3 class="ell grow">{g.name}</h3>
            {#if g.state.recording}
              <span class="pill solid t-rec"><span class="dot pulse"></span>REC</span>
            {:else}
              <span class="pill t-{g.state.running ? toneOfLabel(g.state.activeStatus) : 'idle'}">{g.state.running ? g.state.activeStatus : 'Paused'}</span>
            {/if}
          </div>
          <ul>
            {#each g.members as m, i (m.site + m.username)}
              <li class:active={g.state.activeUsername === m.username && g.state.activeSite === m.site}>
                <span class="idx">{i + 1}</span>
                <span class="ell grow">{m.username} <span class="muted">[{m.site}]</span></span>
                {#if statusOf(g, i)}<span class="pill t-{toneOfLabel(statusOf(g, i))}">{statusOf(g, i)}</span>{/if}
                {#if i > 0}
                  <button class="icon small" title="Make primary" onclick={() => act(`/groups/${enc(g.name)}/primary`, 'PUT', { index: i })}><Icon name="check" size={14} /></button>
                {/if}
                <button class="icon small" title="Remove from group" onclick={() => removeMember(g, m)}><Icon name="x" size={14} /></button>
              </li>
            {:else}
              <li class="muted">No members</li>
            {/each}
          </ul>
          <div class="row wrap">
            {#if g.state.running}
              <button class="small" onclick={() => act(`/groups/${enc(g.name)}/stop`)}><Icon name="stop" size={14} /> Stop</button>
            {:else}
              <button class="small" onclick={() => act(`/groups/${enc(g.name)}/start`)}><Icon name="play" size={14} /> Start</button>
            {/if}
            <button class="small" onclick={() => ((addTo = g.name), (query = ''))}><Icon name="plus" size={14} /> Member</button>
            <span class="grow"></span>
            <button class="small danger" onclick={() => remove(g)}><Icon name="trash" size={14} /></button>
          </div>
        </div>
      {/each}
    </div>
  </div>
</div>

{#if creating}
  <Modal title="New group" onclose={() => (creating = false)}>
    <form id="group-form" class="form" onsubmit={create}>
      <label class="field">
        Name
        <input type="text" bind:value={newName} autocomplete="off" />
      </label>
      {#if picked.length}
        <div class="row wrap">
          {#each picked as b (b.id)}
            <button type="button" class="small" onclick={() => (picked = picked.filter((x) => x !== b))}>{b.username} [{b.siteSlug}] <Icon name="x" size={12} /></button>
          {/each}
        </div>
      {/if}
      {@render picker((b) => ((picked = [...picked, b]), (query = '')))}
    </form>
    {#snippet footer()}
      <button onclick={() => (creating = false)}>Cancel</button>
      <button class="primary" type="submit" form="group-form" disabled={!newName.trim()}>Create</button>
    {/snippet}
  </Modal>
{/if}

{#if addTo}
  <Modal title="Add to {addTo}" onclose={() => (addTo = null)}>
    <div class="form">{@render picker(addMember)}</div>
    {#snippet footer()}
      <button class="primary" onclick={() => (addTo = null)}>Done</button>
    {/snippet}
  </Modal>
{/if}

<style>
  h1 {
    font-size: 18px;
  }
  .filter {
    width: 200px;
  }
  .grid {
    display: grid;
    grid-template-columns: repeat(auto-fill, minmax(320px, 1fr));
    gap: 12px;
  }
  .g {
    padding: 12px;
    display: grid;
    gap: 10px;
    align-content: start;
  }
  h3 {
    font-size: 14.5px;
  }
  ul {
    list-style: none;
    margin: 0;
    padding: 0;
    display: grid;
    gap: 2px;
  }
  li {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 3px 6px;
    border-radius: 6px;
    font-size: 13px;
    min-height: 34px;
  }
  li.active {
    background: var(--accent-bg);
  }
  .idx {
    width: 16px;
    color: var(--faint);
    font-size: 12px;
    text-align: center;
  }
  .form {
    display: grid;
    gap: 12px;
  }
  .matches {
    display: grid;
    min-height: 40px;
  }
  .m {
    justify-content: flex-start;
    color: var(--text);
  }
  .small {
    font-size: 13px;
  }
</style>
