# follow_recap.rs

Paints the automatic recap's region, `24hr recap` identifier, elapsed-day
clock, UTC rolling-window endpoints, reveal count and progress bar. It runs in
the Follow Events overlay before the OBS early return, so stream viewers see
the same identification as the operator. The overlay consumes no input.

Loading/framing and an empty local archive have explicit labels. Empty cached
data never claims that no incidents occurred. Text is clipped inside the panel;
it never overlaps the five-row bottom chyron or reserves sidebar width.
All timing comes from the recap's shared replay; the clock is elapsed window
time rather than UTC time of day. `world_map` owns the draw call.

The header uses `RegionalRecap.region`, including the dedicated Middle East
label. Framing status says “region” for both continental and Middle East views.

When `RegionalRecap.seismic` is active (at least one earthquake occurred in the
recap region), the top-left recap card adds a seismic station/activation summary
line and a companion `Nearest Seismograph` overlay card renders opposite it (top-
right, or stacked below on narrow viewports) showing the nearest station's real
vertical waveform, distance from the epicenter, arrival marker, and an animated
playhead sweep synchronized to the earthquake's activation replay.
