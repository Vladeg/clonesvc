from truenas_api_client import Client

with Client() as c:
    # snapshot query with dataset filter
    try:
        r = c.call("pool.snapshot.query", [["dataset", "=", "Games/zvolnew"]])
        print("snapshot.query [filter]: list len", len(r) if isinstance(r, list) else r)
    except Exception as e:
        print("FAIL snapshot.query [filter]:", str(e)[:110])
    # extent query no args
    try:
        r = c.call("iscsi.extent.query")
        print("extent.query noargs: list len", len(r) if isinstance(r, list) else r)
    except Exception as e:
        print("FAIL extent.query noargs:", str(e)[:110])
    # extent query empty filters
    try:
        r = c.call("iscsi.extent.query", [])
        print("extent.query []: list len", len(r) if isinstance(r, list) else r)
    except Exception as e:
        print("FAIL extent.query []:", str(e)[:110])
    # dataset query with prefix filter (id startswith)
    try:
        r = c.call("pool.dataset.query", [["id", "^", "Games/cln-"]])
        print("dataset.query prefix: list len", len(r) if isinstance(r, list) else r)
    except Exception as e:
        print("FAIL dataset.query prefix:", str(e)[:110])
    print("DONE")