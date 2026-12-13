<script lang="ts">
  import type { Bot } from '../lib/types'
  import { api, app, modelPath, toast } from '../lib/store.svelte'
  import Modal from '../ui/Modal.svelte'

  let { edit, onclose }: { edit?: Bot; onclose: () => void } = $props()

  const LAST_SITE = 'sm_last_site'
  let names = $state(edit?.username ?? '')
  let site = $state(edit?.siteSlug ?? localStorage.getItem(LAST_SITE) ?? app.sites[0]?.slug ?? '')
  let autoStart = $state(true)
  let busy = $state(false)
  let error = $state('')

  // Adding takes several names at once: one per line, or separated by commas / spaces.
  const parsed = $derived([...new Set(names.split(/[\s,;]+/).map((n) => n.trim()).filter(Boolean))])
  const hasSC = $derived(app.sites.some((s) => s.slug === 'SC') && app.sites.some((s) => s.slug === 'SCVR'))

  async function submit(e: Event) {
    e.preventDefault()
    if (!parsed.length || !site || busy) return
    busy = true
    error = ''
    try {
      if (edit) {
        await api(modelPath(edit), 'PUT', { username: parsed[0], site })
        toast('Model updated')
      } else {
        localStorage.setItem(LAST_SITE, site)
        const failed: string[] = []
        for (const username of parsed) {
          try {
            await api('/models', 'POST', { username, site, autoStart })
          } catch (err) {
            failed.push(`${username}: ${(err as Error).message}`)
          }
        }
        const ok = parsed.length - failed.length
        if (ok) toast(ok === 1 ? `Added ${parsed.length === 1 ? parsed[0] : '1 model'}` : `Added ${ok} models`)
        if (failed.length) {
          error = failed.join('\n')
          names = failed.map((f) => f.split(':')[0]).join('\n')
          busy = false
          return
        }
      }
      onclose()
    } catch (err) {
      error = (err as Error).message
    }
    busy = false
  }
</script>

<Modal title={edit ? `Edit ${edit.username}` : 'Add models'} {onclose}>
  <form id="model-form" onsubmit={submit}>
    <label class="field">
      {edit ? 'Username' : 'Usernames'}
      {#if edit}
        <input type="text" bind:value={names} autocomplete="off" spellcheck="false" />
      {:else}
        <textarea rows="4" bind:value={names} placeholder="one per line, or separated by commas" spellcheck="false"></textarea>
      {/if}
    </label>
    <label class="field">
      Site
      <select bind:value={site}>
        {#each app.sites as s (s.slug)}
          <option value={s.slug}>{s.name} ({s.slug})</option>
        {/each}
        {#if hasSC && !edit}<option value="SC*">StripChat + StripChatVR (SC*)</option>{/if}
      </select>
    </label>
    {#if !edit}
      <label class="check"><input type="checkbox" bind:checked={autoStart} /> Start monitoring right away</label>
    {/if}
    {#if error}<pre class="error">{error}</pre>{/if}
  </form>
  {#snippet footer()}
    <button onclick={onclose}>Cancel</button>
    <button class="primary" type="submit" form="model-form" disabled={busy || !parsed.length || !site}>
      {edit ? 'Save' : parsed.length > 1 ? `Add ${parsed.length} models` : 'Add'}
    </button>
  {/snippet}
</Modal>

<style>
  form {
    display: grid;
    gap: 12px;
  }
  .error {
    margin: 0;
    padding: 8px 10px;
    border-radius: 8px;
    background: #ff8a4c18;
    color: var(--err);
    font: inherit;
    font-size: 13px;
    white-space: pre-wrap;
  }
</style>
