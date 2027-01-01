<script lang="ts">
  import { onMount } from 'svelte'
  import { Tween } from 'svelte/motion'
  import { openUrl } from '@tauri-apps/plugin-opener'
  import { disable, enable, isEnabled } from '@tauri-apps/plugin-autostart'
  import { getVersion } from '@tauri-apps/api/app'
  import { check, type Update } from '@tauri-apps/plugin-updater'
  import Mic from '@lucide/svelte/icons/mic'
  import { Button } from '$lib/components/ui/button/index.js'
  import { Label } from '$lib/components/ui/label/index.js'
  import * as Select from '$lib/components/ui/select/index.js'
  import { Switch } from '$lib/components/ui/switch/index.js'
  import TitleBar from '$lib/TitleBar.svelte'
  import Vee from '$lib/Vee.svelte'
  import {
    FULL_STRENGTH,
    fixSpeaker,
    getState,
    makeDefaultMic,
    onState,
    setSettings,
    watchMeters,
    type Meters,
    type Quality,
    type Settings,
    type View,
  } from '$lib/api'

  /** Strength slider, in percent. */
  const STRENGTH_STEP = 5
  const VB_CABLE_URL = 'https://vb-audio.com/Cable/'
  const SPACIE_URL = 'https://spacie.net/'
  // ViuMic runs for days in the tray, so it looks for a new release now and then. It never
  // installs on its own: that would cut the mic mid-call and ask Windows for permission.
  const UPDATE_EVERY_MS = 6 * 60 * 60 * 1000
  const HUM = [
    { value: '50', label: '50 Hz (most of the world)' },
    { value: '60', label: '60 Hz (the Americas)' },
    { value: 'off', label: 'Off' },
  ]
  const QUALITIES: { value: Quality; label: string }[] = [
    { value: 'best', label: 'Best' },
    { value: 'light', label: 'Light, for older PCs' },
  ]
  const FIELD =
    'w-full rounded-lg border-0 bg-secondary px-4 text-base font-medium data-[size=default]:h-12 dark:bg-secondary dark:hover:bg-accent'
  const LINK =
    'cursor-pointer rounded-sm text-foreground underline underline-offset-2 focus-visible:outline-2 focus-visible:outline-ring'

  let view = $state<View>()
  // Delay and CPU: median of the last ~3 s (90 updates), refreshed twice a second and
  // eased, so the numbers read steady instead of flickering every 33 ms.
  const STATS_WINDOW = 90
  const latencyHistory: number[] = []
  const cpuHistory: number[] = []
  const delayMs = new Tween(0, { duration: 400 })
  const cpuPercent = new Tween(0, { duration: 400 })
  const median = (xs: number[]) => [...xs].sort((a, b) => a - b)[xs.length >> 1] ?? 0
  const cpuText = (p: number) => (p < 10 ? `${p.toFixed(1)}%` : `${Math.round(p)}%`)
  const remember = (xs: number[], x: number) => {
    xs.push(x)
    if (xs.length > STATS_WINDOW) xs.shift()
  }
  let meters = $state<Meters>({ inPeak: 0, outPeak: 0, latencyMs: 0, cpuPercent: 0 })
  let startWithWindows = $state(false)
  // Dev builds don't register autostart (see src-tauri): the switch says so instead.
  let autostartAvailable = $state(true)
  // Like autostart, updates exist only in the installed app (see src-tauri).
  const updatesAvailable = !import.meta.env.DEV
  let version = $state('')
  let available = $state<Update | null>(null)
  let updateNote = $state('')
  let checking = $state(false)
  let installing = $state(false)
  // Follows the saved setting, but moves freely while dragging.
  let strength = $state(FULL_STRENGTH)

  $effect(() => {
    if (view)
      strength = view.settings.strength
  })

  onMount(() => {
    const refresh = () => getState().then((v) => (view = v))
    refresh()
    watchMeters((m) => {
      meters = m
      remember(latencyHistory, m.latencyMs)
      remember(cpuHistory, m.cpuPercent)
    })
    const stats = setInterval(() => {
      delayMs.target = median(latencyHistory)
      cpuPercent.target = median(cpuHistory)
    }, 500)
    isEnabled()
      .then((on) => (startWithWindows = on))
      .catch(() => (autostartAvailable = false))
    getVersion().then((v) => (version = v))
    let updates: ReturnType<typeof setInterval> | undefined
    if (updatesAvailable) {
      checkForUpdate(false)
      updates = setInterval(() => checkForUpdate(false), UPDATE_EVERY_MS)
    }
    const unlisten = onState((v) => (view = v))
    // Mics come and go (USB, Bluetooth): refresh the list whenever the window comes back.
    window.addEventListener('focus', refresh)
    return () => {
      unlisten.then((off) => off())
      window.removeEventListener('focus', refresh)
      clearInterval(stats)
      clearInterval(updates)
    }
  })

  async function update(patch: Partial<Settings>) {
    if (!view) return
    const settings = { ...view.settings, ...patch }
    // Right away, so a second change made while the engine restarts doesn't undo this one.
    view.settings = settings
    view = await setSettings(settings)
  }

  /** Background checks stay quiet when offline; a click on "Check now" says what happened. */
  async function checkForUpdate(manual: boolean) {
    if (checking || installing) return
    checking = true
    try {
      available = await check()
      updateNote = available ? '' : manual ? 'You have the latest version.' : ''
    } catch {
      if (manual) updateNote = "Couldn't reach GitHub. Try again later."
    } finally {
      checking = false
    }
  }

  /** Downloads and checks the signed installer, then runs it; Windows asks for permission once. */
  async function installUpdate() {
    if (!available) return
    installing = true
    updateNote = 'Downloading…'
    let total = 0
    let received = 0
    try {
      await available.downloadAndInstall((e) => {
        if (e.event === 'Started') total = e.data.contentLength ?? 0
        if (e.event === 'Progress') {
          received += e.data.chunkLength
          if (total) updateNote = `Downloading… ${Math.round((received / total) * 100)}%`
        }
        if (e.event === 'Finished') updateNote = 'Installing…'
      })
    } catch (e) {
      updateNote = `The update didn't install: ${e}`
      installing = false
    }
  }

  async function setStartWithWindows(on: boolean) {
    await (on ? enable() : disable())
    startWithWindows = await isEnabled()
  }

  const on = $derived(view?.settings.enabled ?? true)
  const mic = $derived(view?.settings.input ?? null)
  const micConnected = $derived(!!mic && !!view?.mics.includes(mic))
  const micOptions = $derived(view ? (mic && !micConnected ? [mic, ...view.mics] : view.mics) : [])
  const muted = $derived(view?.muted ?? false)
  let fixError = $state<string | null>(null)
  async function fix(action: () => Promise<View>) {
    try {
      view = await action()
      fixError = null
    } catch (e) {
      fixError = String(e)
    }
  }

  let settingsOpen = $state(false)

  type Notice = {
    title: string
    text: string
    action?: string
    onclick?: () => void
    /** Something is broken, not just worth knowing. */
    trouble?: boolean
  }
  /** What needs the user, most urgent first. The window shows the first one. */
  const notices = $derived.by(() => {
    const list: Notice[] = []
    if (!view) return list
    if (view.cableMissing)
      list.push({
        title: "The ViuMic microphone isn't installed",
        text: 'Reinstall ViuMic to add it, or install VB-CABLE yourself and restart your PC.',
        action: 'Get VB-CABLE',
        onclick: () => openUrl(VB_CABLE_URL),
        trouble: true,
      })
    else if (view.error)
      list.push({ title: "Your voice isn't reaching apps", text: `${view.error}.`, trouble: true })
    if (fixError)
      list.push({
        title: "That didn't work",
        text: fixError,
        action: 'OK',
        onclick: () => (fixError = null),
        trouble: true,
      })
    if (!view.cableMissing && view.feedIsSpeaker)
      list.push({
        title: "Some sound isn't reaching your speakers",
        text: 'Windows plays calls or other sound into ViuMic Feed.',
        action: 'Send it back',
        onclick: () => fix(fixSpeaker),
      })
    if (available)
      list.push({
        title: `ViuMic ${available.version} is ready`,
        text: updateNote || 'Takes a few seconds and restarts ViuMic.',
        action: installing ? undefined : 'Install',
        onclick: installUpdate,
      })
    // Can last for good, so it comes after the update.
    if (!view.cableMissing && !view.privateOutput && view.privateNote)
      list.push({
        title: 'Screen shares might include your voice',
        text: `ViuMic couldn't hide its audio: ${view.privateNote}.`,
      })
    if (!view.cableMissing && !view.micIsDefault)
      list.push({
        title: 'Make ViuMic your default mic',
        text: 'So your mute key mutes it too.',
        action: 'Make default',
        onclick: () => fix(makeDefaultMic),
      })
    return list
  })

  const hint = $derived(
    muted
      ? 'Muted in Windows. Apps hear silence.'
      : !on
        ? 'Apps hear your mic as it is.'
        : strength > FULL_STRENGTH
          ? 'Also cuts noise the AI lets through, like knocks.'
          : strength < FULL_STRENGTH
            ? 'Leaves a little room sound in.'
            : 'Removes all the noise the AI finds.',
  )
</script>

<svelte:window onkeydown={(e) => e.key === 'Escape' && !e.defaultPrevented && (settingsOpen = false)} />

<div class="flex h-screen flex-col overflow-hidden bg-background text-foreground">
  <TitleBar />

  {#if settingsOpen}
    <main class="flex flex-1 flex-col gap-7 overflow-y-auto p-7">
      <div class="mx-auto flex w-full max-w-md flex-1 flex-col gap-7">
        <div class="flex items-center justify-between">
          <h1 class="text-4xl font-bold tracking-tighter">Settings</h1>
          <Button class="h-11 rounded-full px-6 text-base font-semibold" onclick={() => (settingsOpen = false)}>
            Done
          </Button>
        </div>
        <fieldset>
          <legend class="mb-3 text-lg font-semibold">Quality</legend>
          <div class="grid grid-cols-2 gap-2">
            {#each QUALITIES as q (q.value)}
              <label
                class="grid h-12 cursor-pointer place-items-center rounded-lg bg-secondary font-semibold has-checked:bg-primary has-checked:text-primary-foreground has-focus-visible:outline-3 has-focus-visible:outline-offset-2 has-focus-visible:outline-ring"
              >
                <input
                  type="radio"
                  name="quality"
                  class="sr-only"
                  value={q.value}
                  checked={view?.settings.quality === q.value}
                  onchange={() => update({ quality: q.value })}
                />
                {q.label}
              </label>
            {/each}
          </div>
        </fieldset>
        <div>
          <div class="mb-3 text-lg font-semibold">Remove electrical hum</div>
          <Select.Root
            type="single"
            value={String(view?.settings.humHz ?? 'off')}
            onValueChange={(v) => update({ humHz: v === 'off' ? null : Number(v) })}
          >
            <Select.Trigger class={FIELD} aria-label="Remove electrical hum">
              <span class="flex-1 truncate text-left">
                {HUM.find((h) => h.value === String(view?.settings.humHz ?? 'off'))?.label}
              </span>
            </Select.Trigger>
            <Select.Content>
              {#each HUM as h (h.value)}
                <Select.Item value={h.value} label={h.label}>{h.label}</Select.Item>
              {/each}
            </Select.Content>
          </Select.Root>
        </div>
        <div class="flex items-center justify-between gap-4">
          <Label for="autostart" class="flex-col items-start gap-0.5 text-lg font-semibold">
            Start with Windows
            <span class="text-sm font-normal text-muted-foreground">
              {autostartAvailable ? 'Opens quietly in the tray.' : 'Only in the installed app.'}
            </span>
          </Label>
          <Switch
            id="autostart"
            checked={startWithWindows}
            disabled={!autostartAvailable}
            onCheckedChange={setStartWithWindows}
          />
        </div>
        <div class="flex items-center justify-between gap-4">
          <div class="text-lg font-semibold">
            Updates
            <div class="text-sm font-normal text-muted-foreground" role="status">
              {!updatesAvailable
                ? 'Only in the installed app.'
                : checking
                  ? 'Checking…'
                  : available && !installing
                    ? `Version ${available.version} is ready.`
                    : updateNote || `ViuMic ${version}`}
            </div>
          </div>
          <Button
            variant="secondary"
            class="h-11 rounded-full px-5 text-base font-semibold"
            disabled={!updatesAvailable || checking || installing}
            onclick={() => (available ? installUpdate() : checkForUpdate(true))}
          >
            {available ? 'Install' : 'Check now'}
          </Button>
        </div>
        <!-- VB-Audio lets free apps bundle VB-CABLE as long as they credit and link it. -->
        <footer class="mt-auto text-sm text-muted-foreground">
          ViuMic {version}, a <button class={LINK} onclick={() => openUrl(SPACIE_URL)}>Spacie</button> project. Mic
          driver: <button class={LINK} onclick={() => openUrl(VB_CABLE_URL)}>VB-CABLE by VB-Audio</button>
          (donationware).
        </footer>
      </div>
    </main>
  {:else}
    {#if notices[0]}
      {@const n = notices[0]}
      <div
        role="status"
        class="mr-4 flex shrink-0 items-center gap-3 rounded-r-full py-3 pr-4 pl-7 text-primary-foreground {n.trouble
          ? 'bg-destructive'
          : 'bg-primary'}"
      >
        <div class="min-w-0 flex-1">
          <div class="leading-tight font-bold">{n.title}</div>
          <div class="text-sm leading-snug">{n.text}</div>
        </div>
        {#if n.action}
          <button
            class="h-10 shrink-0 cursor-pointer rounded-full bg-background px-4 text-sm font-semibold text-foreground focus-visible:outline-3 focus-visible:outline-offset-2 focus-visible:outline-background"
            onclick={n.onclick}>{n.action}</button
          >
        {/if}
      </div>
    {/if}
    <main
      class="mx-auto flex min-h-0 w-full max-w-5xl flex-1 flex-col gap-4 overflow-y-auto pb-5 sm:grid sm:grid-cols-[1fr_22rem] sm:gap-x-4"
    >
      <div class="min-h-48 flex-1 px-6 pt-4 sm:pr-2">
        <Vee
          {meters}
          bind:strength
          min={STRENGTH_STEP}
          step={STRENGTH_STEP}
          disabled={!on || !view}
          oncommit={(v) => update({ strength: v })}
        />
      </div>

      <div class="flex flex-col gap-4 px-6 sm:justify-center sm:pl-2">
        <!-- The smallest window has no room for tips, only for "you're muted". -->
        <p class="text-center text-sm text-muted-foreground {muted ? '' : 'max-sm:[@media(max-height:600px)]:hidden'}" role="status">
          {hint}
        </p>
        <button
          class="h-16 shrink-0 cursor-pointer rounded-full text-2xl font-bold tracking-tight transition-colors focus-visible:outline-3 focus-visible:outline-offset-3 focus-visible:outline-ring {on
            ? 'bg-primary text-primary-foreground'
            : 'bg-accent text-accent-foreground'}"
          disabled={!view}
          onclick={() => update({ enabled: !on })}
        >
          Noise removal is {on ? 'on' : 'off'}
        </button>
        <Select.Root type="single" value={mic ?? undefined} onValueChange={(v) => update({ input: v })}>
          <Select.Trigger class={FIELD} aria-label="Microphone">
            <span class="flex min-w-0 flex-1 items-center gap-3 text-left">
              <Mic class="size-5 shrink-0" />
              <span class="truncate">
                {mic ?? 'Choose a microphone'}{mic && !micConnected ? ' (not connected)' : ''}
              </span>
            </span>
          </Select.Trigger>
          <Select.Content>
            {#each micOptions as name (name)}
              <Select.Item value={name} label={name}>
                {name}{name === mic && !micConnected ? ' (not connected)' : ''}
              </Select.Item>
            {/each}
          </Select.Content>
        </Select.Root>
        <div class="flex items-center gap-4 text-sm text-muted-foreground tabular-nums">
          <span>{Math.round(delayMs.current)} ms delay</span>
          <span title="ViuMic's share of your whole processor, like Task Manager shows it">
            {cpuText(cpuPercent.current)} CPU
          </span>
          <Button
            variant="secondary"
            class="ml-auto h-11 rounded-full px-5 text-base font-semibold"
            onclick={() => (settingsOpen = true)}
          >
            Settings
          </Button>
        </div>
      </div>
    </main>
  {/if}
</div>
