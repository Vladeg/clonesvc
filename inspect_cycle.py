import sqlite3, json, sys
sys.stdout.reconfigure(encoding='utf-8')
db = r'C:\DSH_Workspaces\Crack\cf-data\data\clm.db'
c = sqlite3.connect(db)
c.row_factory = sqlite3.Row

def show(title, q, cols, limit=12):
    print("=== " + title + " ===")
    for r in c.execute(q).fetchmany(limit):
        print(" | ".join(f"{k}={str(r[k])[:70]}" for k in cols if k in r.keys()))

# recent history events — the lifecycle sequence
show("history_events (recent)", "select created_at, event_type, severity, message from history_events order by id desc", ["created_at","event_type","severity","message"], 20)

# recent tasks — SWITCH/VERIFY/CLEANUP with payloads
show("tasks (recent)", "select type, status, target_type, target_id, error, created_at from tasks order by id desc", ["type","status","target_type","target_id","error","created_at"], 15)

# a SWITCH task payload
print("=== sample task payloads ===")
for r in c.execute("select type, payload from tasks where type in ('SWITCH','VERIFY','CLEANUP') order by id desc limit 3"):
    print(r["type"], ":", str(r["payload"])[:200])

# policy_assignments — how PCs are assigned to policies/luns
show("policy_assignments", "select policy_id, lun_id, scope_type, scope_group, scope_pc_id, state from policy_assignments", ["policy_id","lun_id","scope_type","scope_group","scope_pc_id","state"])

# published_luns full recent
show("published_luns (recent)", "select computer_id, current_target_version, desired_target_version, status, clone_stage, update_hold, last_switch_at, retry_count, consecutive_switch_failures from published_luns order by updated_at desc", ["computer_id","current_target_version","desired_target_version","status","clone_stage","update_hold","last_switch_at","retry_count","consecutive_switch_failures"], 8)