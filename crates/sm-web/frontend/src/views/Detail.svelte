<script lang="ts">
  import type { Bot } from '../lib/types'
  import { act, modelPath, streamUrl, time } from '../lib/store.svelte'
  import { ago, bytes, duration, tone } from '../lib/util'
  import Modal from '../ui/Modal.svelte'
  import Thumb from '../ui/Thumb.svelte'
  import Icon from '../ui/Icon.svelte'

  let { bot, color, onclose, onedit }: { bot: Bot; color: string; onclose: () => void; onedit: (b: Bot) => void } = $props()

  const GENDERS: Record<number, string> = { 1: 'Female', 2: 'Male', 3: 'Couple', 5: 'Trans woman', 6: 'Trans man', 7: 'Trans', 9: 'Female couple', 10: 'Male couple' }
  const t = $derived(tone(bot))
  const rs = $derived(bot.recordingStats)
  // The MJPEG stream runs only while this panel shows a recording bot.
  let streamOk = $state(true)
  const live = $derived(bot.recording && bot.previewVersion > 0 && streamOk)

  const post = (what: string, text?: string) => act(`${modelPath(bot)}/${what}`, 'POST', undefined, text)

  async function remove() {
    if (!confirm(`Remove ${bot.username} [${bot.siteSlug}] from the list? Recorded files stay on disk.`)) return
    if (await act(modelPath(bot), 'DELETE')) onclose()
  }
</script>

<Modal title="{bot.username} · {bot.siteName}" side {onclose}>
  <div class="view">
    <!-- the last frame shows at once; the stream paints over it when it starts -->
    <Thumb {bot} width={520} {color} fit="contain" />
    {#if live}
      <img class="stream" src={streamUrl(bot)} alt="Live preview" onerror={() => (streamOk = false)} />
    {/if}
  </div>

  <div class="row wrap head">
    {#if bot.recording}
      <span class="pill solid t-rec"><span class="dot pulse"></span>REC {duration(rs.durationSec)}</span>
    {/if}
    <span class="pill t-{t}">{bot.statusText}</span>
    <span class="muted">for {ago(bot.lastStatusChangeMs, time.now)}</span>
    {#if bot.mobile}<span class="pill">mobile</span>{/if}
    {#if bot.useProxy}<span class="pill" style:--c="var(--accent)">proxy</span>{/if}
    {#if !bot.running}<span class="pill">paused</span>{/if}
  </div>

  <div class="acts">
    {#if bot.running}
      <button onclick={() => post('stop', 'Stopped')}><Icon name="stop" size={15} /> Stop</button>
    {:else}
      <button class="primary" onclick={() => post('start', 'Started')}><Icon name="play" size={15} /> Start</button>
    {/if}
    <button onclick={() => post('restart', 'Restarted')}><Icon name="restart" size={15} /> Restart</button>
    <button onclick={() => post('resync')}><Icon name="sync" size={15} /> Resync</button>
    <button class:on={bot.useProxy} onclick={() => act(`${modelPath(bot)}/proxy`, 'PUT', { useProxy: !bot.useProxy }, bot.useProxy ? 'Proxy off' : 'Proxy on')}>
      <Icon name="shield" size={15} /> Proxy
    </button>
    <button onclick={() => post('move')} disabled={!bot.fileCount}><Icon name="move" size={15} /> Move files</button>
    <button onclick={() => onedit(bot)}><Icon name="edit" size={15} /> Edit</button>
    {#if bot.websiteUrl}
      <a class="btn" href={bot.websiteUrl} target="_blank" rel="noreferrer noopener"><Icon name="ext" size={15} /> Open room</a>
    {/if}
    <button class="danger" onclick={remove}><Icon name="trash" size={15} /> Remove</button>
  </div>

  {#if bot.lastError}
    <div class="error">{bot.lastError}{#if bot.lastHttpCode} (HTTP {bot.lastHttpCode}){/if}{#if bot.consecutiveErrors > 1} · {bot.consecutiveErrors} in a row{/if}</div>
  {/if}

  <dl>
    {#if bot.recording}
      <dt>Written</dt>
      <dd>{bytes(rs.bytesWritten)} · {rs.segmentsRecorded} segments</dd>
      <dt>Speed</dt>
      <dd>{rs.currentSpeed.toFixed(2)}x{#if rs.recordingWidth} · {rs.recordingWidth}×{rs.recordingHeight}{/if}</dd>
      <dt>Stalls / restarts</dt>
      <dd>{rs.stallsDetected} / {rs.restartsPerformed}</dd>
      <dt>File</dt>
      <dd class="mono brk">{rs.currentFile || bot.currentFile}</dd>
    {/if}
    <dt>On disk</dt>
    <dd>{bot.fileCount} files · {bytes(bot.totalBytes)}</dd>
    {#if bot.groupName}
      <dt>Group</dt>
      <dd>{bot.groupName}</dd>
    {/if}
    {#if GENDERS[bot.gender]}
      <dt>Gender</dt>
      <dd>{GENDERS[bot.gender]}</dd>
    {/if}
    {#if bot.country}
      <dt>Country</dt>
      <dd>{bot.country}</dd>
    {/if}
    {#if bot.roomId}
      <dt>Room id</dt>
      <dd class="mono">{bot.roomId}</dd>
    {/if}
    <dt>Site</dt>
    <dd>{bot.siteName} ({bot.siteSlug})</dd>
  </dl>
</Modal>

<style>
  .view {
    position: relative;
    margin: -16px -16px 14px;
    background: #000;
  }
  .stream {
    position: absolute;
    inset: 0;
    width: 100%;
    height: 100%;
    object-fit: contain;
  }
  .head {
    margin-bottom: 12px;
  }
  .acts {
    display: grid;
    grid-template-columns: repeat(auto-fill, minmax(128px, 1fr));
    gap: 8px;
    margin-bottom: 14px;
  }
  .btn {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 6px;
    height: 34px;
    border-radius: 8px;
    border: 1px solid var(--line-2);
    background: var(--bg-3);
    color: var(--text);
    text-decoration: none;
  }
  .error {
    margin-bottom: 14px;
    padding: 8px 10px;
    border-radius: 8px;
    background: #ff8a4c18;
    color: var(--err);
    font-size: 13px;
  }
  dl {
    display: grid;
    grid-template-columns: 130px 1fr;
    gap: 7px 12px;
    margin: 0;
    font-size: 13px;
  }
  dt {
    color: var(--muted);
  }
  dd {
    margin: 0;
    min-width: 0;
  }
  .brk {
    word-break: break-all;
  }
</style>
