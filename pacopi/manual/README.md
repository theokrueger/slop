# pacopi end-user manual

Black-and-white A4 end-user manual (manual revision A, matching the board
revision), written in LaTeX with TikZ diagrams.

Files:

- `pacopi-manual.tex` — manual source
- `pacopi-manual.pdf` — compiled manual

Build from this directory:

```sh
pdflatex pacopi-manual.tex
pdflatex pacopi-manual.tex   # second pass resolves TOC and page references
```

Contents: front page with contents and quick start, first principles and
signal flow, panel layout notes, every slider and selector with
ranges/defaults/behaviour, waveform/filter/ADSR/LFO/arpeggiator/sequencer/
clock/pitch/bender diagrams, save/load and soft takeover,
five example patches, control reference, and troubleshooting.
