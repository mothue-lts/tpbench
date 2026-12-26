# tpbench

How well does your terminal perform? Let's find out.

```sh
cargo install --path .   # installs the `tpb` command
tpb                      # run everything and show the results
tpb --quick              # short version (a single run, ignoring variance)
tpb --runs 5             # set the number of runs; shows the median and range
tpb --size 120x40        # set the area to put load on
tpb --visual             # show the color/glyph visual check pages first
tpb --json result.json   # save JSON to the given path
tpb --no-bench           # only probe feature support and list the results
tpb --plain              # plain output: ASCII tables, no color
```

- Press `q` or Ctrl-C to abort a run.
- I/O goes through `/dev/tty`, so `tpb > out.txt` does not disturb the measurements.

## Comparing results

- The data sent is fixed by `--size`, so it does not change with the window size. However, the cost of scrolling, erasing, and IL/DL depends on the actual grid, so for a strict comparison you should also match the window's cols×rows.
- On terminals that support it, mode 2027 (grapheme clustering) is turned on during measurement so that conditions match.
- Throughput is reported as the median and range (±%) across runs; latency is reported as percentiles over the pooled samples from all runs.
- fps is the number of frames parsed, not the on-screen frame rate.
- The range (±%) is the spread within a single invocation. Results can vary by more than that between invocations. Closing heavy apps before testing is recommended.

## Notes

- Inside tmux/screen/zellij, the performance and feature support measured are those of the multiplexer, not the outer terminal.
- Behavior tests are skipped on terminals that do not respond to CPR.
- Unknown escape sequences (APC/OSC/DCS) are sent even to terminals that do not support them, so very old terminals may show garbled text.
- On Windows, ConPTY/conhost may sit between tpbench and the terminal, in which case the measured speed includes its processing time.
- On Windows, queries may also be answered by ConPTY rather than by the terminal itself.
