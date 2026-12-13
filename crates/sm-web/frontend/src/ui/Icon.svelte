<script lang="ts" module>
  // 24x24 stroke icons; only what the dashboard uses.
  const paths: Record<string, string> = {
    grid: 'M4 4h7v7H4zM13 4h7v7h-7zM4 13h7v7H4zM13 13h7v7h-7z',
    list: 'M4 6h16M4 12h16M4 18h16',
    users: 'M16 19v-1a4 4 0 0 0-4-4H7a4 4 0 0 0-4 4v1M9.5 10a3.5 3.5 0 1 0 0-7 3.5 3.5 0 0 0 0 7M21 19v-1a4 4 0 0 0-3-3.9M15.5 3.2a3.5 3.5 0 0 1 0 6.6',
    link: 'M10 14a4 4 0 0 0 5.7 0l3-3a4 4 0 0 0-5.700-5.700l-1 1M14 10a4 4 0 0 0-5.700 0l-3 3a4 4 0 0 0 5.700 5.700l1-1',
    folder: 'M3 7a2 2 0 0 1 2-2h4l2 2.500h8a2 2 0 0 1 2 2V17a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z',
    logs: 'M5 4h14v16H5zM8.500 8.500h7M8.500 12h7M8.500 15.500h4',
    settings: 'M4 7h9M17 7h3M4 17h3M11 17h9M15 4.500v5M9 14.500v5',
    play: 'M7 4.500v15l12-7.500z',
    stop: 'M6 6h12v12H6z',
    restart: 'M20 11a8 8 0 1 0-2.300 6M20 4.500V11h-6.500',
    plus: 'M12 5v14M5 12h14',
    trash: 'M4 7h16M9 7V4.500h6V7M6.500 7l1 12.500h9l1-12.500',
    edit: 'M4 20h4L19 9l-4-4L4 16zM13.500 6.500l4 4',
    x: 'M6 6l12 12M18 6L6 18',
    search: 'M11 18a7 7 0 1 0 0-14 7 7 0 0 0 0 14M20 20l-4-4',
    check: 'M5 12.500l4.500 4.500L19 7.500',
    ext: 'M14 5h5v5M19 5l-8 8M11 6H6a1 1 0 0 0-1 1v11a1 1 0 0 0 1 1h11a1 1 0 0 0 1-1v-5',
    out: 'M15 4.500h3.500a1 1 0 0 1 1 1v13a1 1 0 0 1-1 1H15M10 8l-4 4 4 4M6 12h9',
    sync: 'M4 12a8 8 0 0 1 14-5.300M20 12a8 8 0 0 1-14 5.300M18 3v4h-4M6 21v-4h4',
    move: 'M4 7h9l-3-3M20 17h-9l3 3M13 7l-3 3M11 17l3-3',
    shield: 'M12 3.500l7 3v5c0 4.500-3 7.600-7 9-4-1.400-7-4.500-7-9v-5z',
    down: 'M12 4v12M7 11.500l5 5 5-5M5 20h14',
    merge: 'M6 4v6a6 6 0 0 0 6 6h6M18 16l-3-3M18 16l-3 3M6 20v-4',
    help: 'M12 21a9 9 0 1 0 0-18 9 9 0 0 0 0 18M9.500 9.500a2.500 2.500 0 1 1 3.500 2.300c-.700.300-1 .900-1 1.700M12 17v.100',
    more: 'M5 12h.100M12 12h.100M19 12h.100',
    disk: 'M4 6.500C4 5 7.600 4 12 4s8 1 8 2.500v11c0 1.500-3.600 2.500-8 2.500s-8-1-8-2.500zM4 6.500C4 8 7.600 9 12 9s8-1 8-2.500M4 12c0 1.500 3.600 2.500 8 2.500s8-1 8-2.500',
    back: 'M15 5l-7 7 7 7',
    sun: 'M12 16.500a4.500 4.500 0 1 0 0-9 4.500 4.500 0 0 0 0 9M12 2.500v2M12 19.500v2M2.500 12h2M19.500 12h2M5.300 5.300l1.400 1.400M17.300 17.300l1.400 1.400M5.300 18.700l1.400-1.400M17.300 6.700l1.400-1.400',
    moon: 'M20 14.500A8 8 0 0 1 9.500 4a8 8 0 1 0 10.500 10.500z',
    film:'M4 5h16v14H4zM8 5v14M16 5v14M4 9.500h4M16 9.500h4M4 14.500h4M16 14.500h4',
  }
</script>

<script lang="ts">
  let { name, size = 18 }: { name: string; size?: number } = $props()
</script>

<svg width={size} height={size} viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
  <path d={paths[name] ?? ''} />
</svg>
