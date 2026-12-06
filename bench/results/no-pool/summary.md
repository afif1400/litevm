| Workload | Tool | Median | p90 | Min | Max | Runs | LiteVM/SmolVM (median) |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| cold-start | litevm | 0.111 s | 0.115 s | 0.106 s | 0.119 s | 20 |  |
| cold-start | smolvm | 0.119 s | 0.122 s | 0.115 s | 0.124 s | 20 | 0.94 |
| one-file-edit | litevm | 0.121 s | 0.124 s | 0.108 s | 0.126 s | 20 |  |
| one-file-edit | smolvm | 0.172 s | 0.176 s | 0.164 s | 0.192 s | 20 | 0.70 |
| pytest | litevm | 0.434 s | 0.451 s | 0.425 s | 0.462 s | 20 |  |
| pytest | smolvm | 0.828 s | 0.875 s | 0.734 s | 0.910 s | 20 | 0.52 |
| ten-fresh-vms | litevm | 1.156 s | 1.173 s | 1.136 s | 1.183 s | 20 |  |
| ten-fresh-vms | smolvm | 1.257 s | 1.297 s | 1.231 s | 1.342 s | 20 | 0.92 |
| ten-in-one-vm | litevm | 0.243 s | 0.248 s | 0.230 s | 0.261 s | 20 |  |
| ten-in-one-vm | smolvm | 0.532 s | 0.545 s | 0.517 s | 0.549 s | 20 | 0.46 |
