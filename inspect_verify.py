import sqlite3, sys
sys.stdout.reconfigure(encoding='utf-8')
db = r'C:\DSH_Workspaces\Crack\cf-data\data\clm.db'
c = sqlite3.connect(db)
c.row_factory = sqlite3.Row

def show(title, q, cols, limit=6):
    print("=== " + title + " ===")
    for r in c.execute(q).fetchmany(limit):
        print(" | ".join(f"{k}={str(r[k])[:90]}" for k in cols if k in r.keys()))

# agents — what the Windows agent reports
show("agents (schema)", "pragma table_info(agents)", ["name"], 40)
show("agents (data)", "select hostname, agent_version, modules_status, last_heartbeat_at, rustdesk_status from agents", ["hostname","agent_version","modules_status","last_heartbeat_at","rustdesk_status"])

# agent_telemetry payload
show("agent_telemetry", "select module, payload from agent_telemetry", ["module","payload"], 5)

# published_luns full schema — verification/trust fields
show("published_luns (schema)", "pragma table_info(published_luns)", ["name"], 40)

# history around a recent SWITCH -> VERIFY -> IN_SYNC
print("=== history around a switch (computer 6) ===")
for r in c.execute("select created_at, event_type, message from history_events where message like '%6%' and event_type in ('SWITCH','VERIFY','PUBLISH_TRANSITION','CLEANUP') order by id desc limit 8"):
    print(r["created_at"], r["event_type"], str(r["message"])[:80])

# VERIFY task full record
show("VERIFY tasks (full)", "select id, type, status, target_type, target_id, payload, error, started_at, completed_at from tasks where type='VERIFY' order by id desc", ["id","status","target_id","payload","error","started_at","completed_at"], 3)