#!/usr/bin/env python3
"""Offline audio measurements for the WAV produced by `cargo sim -- --render`.

The VCO is a saw/pulse source, so classical THD is not a useful number for the
raw output: the harmonics are the sound.  This script reports what matters for
the DAC path instead: full-scale peak, RMS, crest, DC, noise floor and the
strongest spectral peaks.  For a sine test source, pass `--thd` and the script
also reports THD+N relative to the largest bin.
"""
import argparse
import wave

import numpy as np


def read_wav(path):
    with wave.open(path, "rb") as f:
        n = f.getnframes()
        raw = f.readframes(n)
        rate = f.getframerate()
    return np.frombuffer(raw, dtype="<i2").astype(np.float64) / 32768.0, rate


def db(x):
    return 20.0 * np.log10(max(float(x), 1e-12))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("wav")
    ap.add_argument("--thd", action="store_true", help="input is a steady sine")
    ap.add_argument("--nfft", type=int, default=8192)
    a = ap.parse_args()
    x, rate = read_wav(a.wav)
    peak = np.max(np.abs(x))
    rms = np.sqrt(np.mean(x * x))
    dc = np.mean(x)
    crest = peak / max(rms, 1e-12)
    print(f"file        {a.wav}")
    print(f"samples     {len(x)} at {rate} Hz ({len(x)/rate:.2f} s)")
    print(f"peak        {peak:.6f}  ({db(peak):.2f} dBFS)")
    print(f"rms         {rms:.6f}  ({db(rms):.2f} dBFS)")
    print(f"crest       {crest:.2f}  ({db(crest):.2f} dB)")
    print(f"dc          {dc:+.6f}  ({db(abs(dc)):.2f} dBFS)")

    # Spectral analysis over Hann-windowed frames.
    n = min(a.nfft, len(x))
    hop = n // 2
    win = np.hanning(n)
    specs = []
    for start in range(0, len(x) - n + 1, hop):
        seg = x[start:start+n] * win
        specs.append(np.abs(np.fft.rfft(seg)) / (np.sum(win) / 2))
    if not specs:
        raise SystemExit("file too short for the requested nfft")
    S = np.mean(np.array(specs), axis=0)
    freqs = np.fft.rfftfreq(n, 1.0 / rate)
    # Ignore DC and sub-audio bins for the noise-floor estimate.
    band = (freqs >= 20.0) & (freqs <= 20000.0)
    floor = np.median(S[band])
    print(f"noise floor {db(floor):.2f} dBFS/bin  (median 20 Hz..20 kHz, {n}-point Hann)")
    top = np.argsort(S[band])[-8:][::-1]
    print("strongest bins:")
    for i in top:
        f = freqs[band][i]
        print(f"  {f:8.1f} Hz  {db(S[band][i]):7.2f} dBFS")

    if a.thd:
        # Assume the largest bin is the fundamental; sum the rest as THD+N.
        k = int(np.argmax(S[band]))
        fund = S[band][k]
        rest = np.sqrt(max(np.sum(S[band] ** 2) - fund ** 2, 0.0))
        print(f"THD+N       {db(rest / max(fund, 1e-12)):.2f} dB "
              f"({100.0 * rest / max(fund, 1e-12):.3f} %)")


if __name__ == "__main__":
    main()
