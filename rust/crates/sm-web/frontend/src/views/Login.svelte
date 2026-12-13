<script lang="ts">
  import { login } from '../lib/store.svelte'

  let username = $state('')
  let password = $state('')
  let error = $state('')
  let busy = $state(false)

  async function submit(e: Event) {
    e.preventDefault()
    busy = true
    error = ''
    try {
      await login(username.trim(), password)
    } catch (err) {
      error = (err as Error).message
    }
    busy = false
  }
</script>

<div class="wrap">
  <form class="card" onsubmit={submit}>
    <div class="logo"><span class="dot"></span> StreaMonitor</div>
    <label class="field">
      User name
      <!-- svelte-ignore a11y_autofocus -->
      <input type="text" bind:value={username} autocomplete="username" autocapitalize="none" autofocus />
    </label>
    <label class="field">
      Password
      <input type="password" bind:value={password} autocomplete="current-password" />
    </label>
    {#if error}<div class="error">{error}</div>{/if}
    <button class="primary" type="submit" disabled={busy || !username}>{busy ? 'Signing in…' : 'Sign in'}</button>
  </form>
</div>

<style>
  .wrap {
    height: 100%;
    display: grid;
    place-items: center;
    padding: 16px;
    background: radial-gradient(60% 50% at 50% 0%, color-mix(in srgb, var(--accent) 16%, transparent), transparent), var(--bg);
  }
  form {
    width: min(340px, 100%);
    padding: 24px;
    display: grid;
    gap: 14px;
  }
  .logo {
    display: flex;
    align-items: center;
    gap: 10px;
    font-size: 18px;
    font-weight: 700;
    margin-bottom: 4px;
  }
  .dot {
    width: 12px;
    height: 12px;
    color: var(--rec);
  }
  .error {
    color: var(--err);
    font-size: 13px;
  }
  button {
    height: 38px;
  }
</style>
