#!/bin/sh
# controlled test of WebSocket method params format via midclt (25.10 uses WS)
set -x
# 1. create temp snapshot (named-dict params)
midclt call pool.snapshot.create '{"dataset":"Games/zvolnew","name":"wstest1"}' 2>&1 | head -c 300
echo "---create done---"
# 2. clone it (named-dict params)
midclt call pool.snapshot.clone '{"snapshot":"Games/zvolnew@wstest1","dataset_dst":"Games/wstestclone"}' 2>&1 | head -c 300
echo "---clone done---"
# 3. delete clone (id as string)
midclt call pool.dataset.delete 'Games/wstestclone' 2>&1 | head -c 300
echo "---dataset delete done---"
# 4. delete snapshot (id as string)
midclt call pool.snapshot.delete 'Games/zvolnew@wstest1' 2>&1 | head -c 300
echo "---snapshot delete done---"