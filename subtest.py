from truenas_api_client import Client
import time, sys
sys.stdout.reconfigure(encoding='utf-8')

seen = set()
with Client() as c:
    payload = c.event_payload()
    def cb(mtype, message):
        params = message.get('params', {}) if isinstance(message, dict) else {}
        coll = params.get('collection', '?')
        msg = params.get('msg', '?')
        key = f"{mtype}:{coll}"
        if key not in seen:
            seen.add(key)
            print(f"EVENT {mtype} collection={coll} msg={msg}", flush=True)
    # subscribe to ALL collection updates (empty name = all events)
    c.subscribe("", cb, payload)
    time.sleep(120)
    print("distinct event collections seen:", sorted(seen), flush=True)