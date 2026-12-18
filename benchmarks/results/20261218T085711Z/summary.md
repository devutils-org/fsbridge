# Benchmark summary (20261218T085711Z)

date: 20261218T085711Z  
git: cf6af93 4 uncommitted  
kernel: Linux 7.3.7-arch1-1  
cpu:  AMD Ryzen 9 3900X 12-Core Processor x24  
mem: 62.7022 GiB  
work fs: btrfs /dev/nvme0n1p3  
disk: WD_BLACK SN850X 2000GB  
cp: cp (GNU coreutils) 9.12  
fsbridge: fsbridge 0.1.0  
e2fsprogs: debugfs 1.47.4 (6-Mar-2025)  
params: reps=3 large=4x1024MiB small=20000x4KiB  
rsync version: rsync  version 3.5.2  protocol version 33  

Wall time includes `sync -f` of the destination; source page cache evicted before each run.

| scenario | tool | runs | median wall (s) | min-max (s) | throughput (MiB/s) | user+sys (s) | peak RSS (MiB) | exit codes |
|---|---|---|---|---|---|---|---|---|
| large | cp -a --reflink=never | 3 | 2.61 | 2.60-2.79 | 1571 | 1.30 | 4 | [0] |
| large | rsync -a --whole-file (container) | 3 | 4.93 | 4.61-4.95 | 831 | 5.22 | 2 | [0] |
| large | fsbridge --verify fast | 3 | 1.81 | 1.79-1.81 | 2268 | 7.14 | 20 | [0] |
| large | fsbridge --verify verified | 3 | 1.99 | 1.98-2.03 | 2058 | 8.82 | 20 | [0] |
| large | fsbridge --verify verified -j16 | 3 | 1.97 | 1.94-2.01 | 2077 | 8.84 | 20 | [0] |
| large | fsbridge --verify fast --no-journal | 3 | 2.24 | 2.22-2.24 | 1833 | 6.03 | 20 | [0] |
| large | cp -a --reflink=always (clone, NOT a data copy) | 3 | 0.01 | 0.01-0.01 | 445080 | 0.01 | 4 | [0] |
| small | cp -a --reflink=never | 3 | 2.47 | 2.37-2.57 | 32 | 1.32 | 4 | [0] |
| small | rsync -a --whole-file (container) | 3 | 1.74 | 1.74-1.75 | 45 | 2.03 | 2 | [0] |
| small | fsbridge --verify fast | 3 | 1.95 | 1.88-2.01 | 40 | 5.23 | 65 | [0] |
| small | fsbridge --verify verified | 3 | 2.43 | 2.40-2.58 | 32 | 5.69 | 70 | [0] |
| small | fsbridge --verify verified -j16 | 3 | 1.74 | 1.73-1.81 | 45 | 9.66 | 108 | [0] |
| small | fsbridge --verify fast --no-journal | 3 | 1.93 | 1.91-1.95 | 41 | 5.13 | 56 | [0] |
| small | cp -a --reflink=always (clone, NOT a data copy) | 3 | 0.85 | 0.83-0.86 | 92 | 0.77 | 4 | [0] |
| image | debugfs rdump | 3 | 9.44 | 9.25-9.86 | 442 | 7.30 | 4 | [0] |
| image | fsbridge --verify fast | 3 | 3.37 | 3.33-3.43 | 1239 | 12.23 | 108 | [0] |
| image | fsbridge --verify verified | 3 | 3.60 | 3.59-3.61 | 1161 | 14.32 | 110 | [0] |

Data: large = 4.00 GiB, small = 78.1 MiB in files of 4 KiB; image = both sets in one ext4 image.
