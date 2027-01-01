<!--
  ViuMic's logo as its controls: the left arm is your raw mic level, the right arm is what apps
  hear, and the capsule is the strength slider.
-->
<script lang="ts">
  import type { Meters } from './api'

  let {
    meters,
    strength = $bindable(),
    min,
    step,
    disabled,
    oncommit,
  }: {
    meters: Meters
    strength: number
    min: number
    step: number
    disabled: boolean
    oncommit: (strength: number) => void
  } = $props()

  /** dBFS at the bottom of the arms. */
  const FLOOR_DB = -66
  // Coordinates of assets/mark.svg, with the V split down the middle.
  const ARM = { top: 128, bottom: 488 }
  const RAW_ARM = '20,128 132,128 252,387 252,488 200,488'
  const CLEAN_ARM = '492,128 380,128 260,387 260,488 312,488'
  const CAPSULE = { x: 197, y: 24, width: 118, height: 234 }

  /** Where an arm's fill starts, for a linear peak. */
  const fillTop = (peak: number) => {
    const level = Math.max(0, 1 - (20 * Math.log10(Math.max(peak, 1e-6))) / FLOOR_DB)
    return ARM.bottom - Math.min(level, 1) * (ARM.bottom - ARM.top)
  }
</script>

<!-- As big as fits both ways: sized from the space around it. -->
<div class="grid size-full place-items-center" style="container-type: size">
  <div class="relative" style="width: min(100cqw, 100.8cqh); aspect-ratio: 484 / 480">
    <input
      type="range"
      {min}
      max="100"
      {step}
      {disabled}
      bind:value={strength}
      onchange={() => oncommit(strength)}
      aria-label="Strength"
      aria-valuetext="{strength}%"
      class="peer absolute z-10 m-0 cursor-ns-resize opacity-0 disabled:cursor-not-allowed"
      style="left: 37.8%; top: 1.7%; width: 24.4%; height: 48.7%; writing-mode: vertical-lr; direction: rtl"
    />
    <div
      class="pointer-events-none absolute rounded-full peer-focus-visible:outline-3 peer-focus-visible:outline-offset-4 peer-focus-visible:outline-foreground"
      style="left: 37.8%; top: 1.7%; width: 24.4%; height: 48.7%"
    ></div>
    <!-- Each label stands on its arm, whatever the size. -->
    <div
      class="absolute inset-x-[1.2%] bottom-[78.5%] flex items-end justify-between leading-tight font-semibold"
      style="font-size: clamp(0.75rem, 4.2cqmin, 1.25rem)"
    >
      <span class="w-[35%] text-muted-foreground">Your mic</span>
      <span class="w-[35%] text-right">What apps hear</span>
    </div>
    <svg viewBox="14 16 484 480" class="block size-full" aria-hidden="true">
      <defs>
        <clipPath id="raw-level"><rect x="0" y={fillTop(meters.inPeak)} width="256" height="480" /></clipPath>
        <clipPath id="clean-level"><rect x="256" y={fillTop(meters.outPeak)} width="256" height="480" /></clipPath>
        <clipPath id="capsule"><rect {...CAPSULE} rx={CAPSULE.width / 2} /></clipPath>
      </defs>
      <polygon points={RAW_ARM} class="fill-muted" />
      <polygon points={CLEAN_ARM} class="fill-muted" />
      <polygon points={RAW_ARM} class="fill-raw" clip-path="url(#raw-level)" />
      <polygon points={CLEAN_ARM} class="fill-primary" clip-path="url(#clean-level)" />
      <g clip-path="url(#capsule)">
        <rect {...CAPSULE} class="fill-accent" />
        <rect
          {...CAPSULE}
          y={CAPSULE.y + CAPSULE.height * (1 - strength / 100)}
          class={disabled ? 'fill-muted-foreground' : 'fill-destructive'}
        />
      </g>
      <text
        x="256"
        y="216"
        text-anchor="middle"
        class={strength < 30 ? 'fill-foreground' : 'fill-background'}
        style="font-size: 37px; font-weight: 700; letter-spacing: -0.04em">{strength}%</text
      >
    </svg>
  </div>
</div>
