| Workload | Tool | Median | p90 | Min | Max | Runs | LiteVM/SmolVM (median) |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| cold-start | litevm | 0.395 s | 0.409 s | 0.329 s | 0.453 s | 20 |  |
| cold-start | smolvm | 0.122 s | 0.133 s | 0.118 s | 0.156 s | 20 | 3.23 |
| one-file-edit | litevm | 0.412 s | 0.434 s | 0.351 s | 0.442 s | 20 |  |
| one-file-edit | smolvm | 0.179 s | 0.197 s | 0.171 s | 0.202 s | 20 | 2.31 |
| pytest | litevm | 0.967 s | 1.034 s | 0.903 s | 1.081 s | 20 |  |
| pytest | smolvm | 0.829 s | 0.892 s | 0.704 s | 0.918 s | 20 | 1.17 |
| ten-fresh-vms | litevm | 3.886 s | 4.011 s | 3.685 s | 4.150 s | 20 |  |
| ten-fresh-vms | smolvm | 1.253 s | 1.288 s | 1.207 s | 1.440 s | 20 | 3.10 |
| ten-in-one-vm | litevm | 0.326 s | 0.332 s | 0.293 s | 0.340 s | 20 |  |
| ten-in-one-vm | smolvm | 0.521 s | 0.537 s | 0.508 s | 0.548 s | 20 | 0.62 |
