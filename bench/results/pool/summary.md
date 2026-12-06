| Workload | Tool | Median | p90 | Min | Max | Runs | LiteVM/SmolVM (median) |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| cold-start | litevm | 0.039 s | 0.041 s | 0.038 s | 0.042 s | 20 |  |
| cold-start | smolvm | 0.119 s | 0.125 s | 0.116 s | 0.144 s | 20 | 0.33 |
| one-file-edit | litevm | 0.046 s | 0.048 s | 0.044 s | 0.049 s | 20 |  |
| one-file-edit | smolvm | 0.173 s | 0.175 s | 0.165 s | 0.180 s | 20 | 0.26 |
| pytest | litevm | 0.420 s | 0.431 s | 0.412 s | 0.437 s | 20 |  |
| pytest | smolvm | 0.822 s | 0.918 s | 0.658 s | 0.934 s | 20 | 0.51 |
| ten-fresh-vms | litevm | 0.407 s | 0.413 s | 0.389 s | 0.415 s | 20 |  |
| ten-fresh-vms | smolvm | 1.290 s | 1.319 s | 1.231 s | 1.342 s | 20 | 0.32 |
| ten-in-one-vm | litevm | 0.247 s | 0.264 s | 0.231 s | 0.273 s | 20 |  |
| ten-in-one-vm | smolvm | 0.584 s | 0.639 s | 0.529 s | 0.656 s | 20 | 0.42 |
