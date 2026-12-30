import sqlite3
db = r'C:\DSH_Workspaces\Crack\cf-data\data\clm.db'
c = sqlite3.connect(db)
c.row_factory = sqlite3.Row

def tables():
    return [r[0] for r in c.execute("select name from sqlite_master where type='table'")]

# lun_metadata_markers — mechanism for verifying the connected clone
if 'lun_metadata_markers' in tables():
    cols = [r[1] for r in c.execute('pragma table_info(lun_metadata_markers)')]
    print("lun_metadata_markers cols:", cols)
    for r in c.execute('select * from lun_metadata_markers limit 4'):
        print("  ", dict(r))

# task types — operation flow
print("=== tasks types ===")
for r in c.execute('select type, count(*) n from tasks group by type order by n desc'):
    print(f"  {r['type']}: {r['n']}")

# history event types — the lifecycle events
print("=== history_events types ===")
for r in c.execute('select event_type, count(*) n from history_events group by event_type order by n desc limit 25'):
    print(f"  {r['event_type']}: {r['n']}")

# published_luns full state machine fields
print("=== published_luns all cols ===")
cols = [r[1] for r in c.execute('pragma table_info(published_luns)')]
print(cols)