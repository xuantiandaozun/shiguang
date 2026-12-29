import { useEffect, useMemo, useState } from "react";
import { confirm } from "@tauri-apps/plugin-dialog";
import {
  DatabaseProfileSummary,
  DbQueryResponse,
  DbSchemaResponse,
  DbTableInfo,
  ipc,
  onEvent,
  ServerConnection,
  UpsertDatabaseRequest,
} from "../lib/ipc";
import Icon from "./Icon";

const ENV_BADGE: Record<string, string> = {
  prod: "bg-red-50 text-red-700 border-red-200",
  staging: "bg-amber-50 text-amber-800 border-amber-200",
  dev: "bg-emerald-50 text-emerald-700 border-emerald-200",
};

const blankForm = (): UpsertDatabaseRequest => ({
  name: "",
  db_type: "mysql",
  env: "dev",
  group: "",
  host: "127.0.0.1",
  port: 3306,
  database: "",
  username: "root",
  ssl_mode: "preferred",
  ssh_server_id: null,
  read_only: false,
  note: "",
  password: "",
});

type RightView = "data" | "schema" | "sql";

function formatCell(val: unknown): string {
  if (val === null || val === undefined) return "NULL";
  if (typeof val === "object") {
    try {
      return JSON.stringify(val);
    } catch {
      return String(val);
    }
  }
  return String(val);
}

export default function DatabasesTab() {
  const [dbs, setDbs] = useState<DatabaseProfileSummary[]>([]);
  const [servers, setServers] = useState<ServerConnection[]>([]);
  const [envFilter, setEnvFilter] = useState<string>("all");
  const [selectedDbId, setSelectedDbId] = useState<string | null>(null);

  // 左侧对象树：当前选中连接的表列表
  const [tablesByDb, setTablesByDb] = useState<Record<string, { database: string; tables: DbTableInfo[] }>>({});
  const [tablesLoading, setTablesLoading] = useState(false);
  const [tablesError, setTablesError] = useState<string | null>(null);
  const [tableSearch, setTableSearch] = useState("");
  const [selectedTable, setSelectedTable] = useState<DbTableInfo | null>(null);

  // 右侧工作区
  const [rightView, setRightView] = useState<RightView>("data");
  const [pageSize, setPageSize] = useState(100);
  const [pageIndex, setPageIndex] = useState(0);
  const [dataResult, setDataResult] = useState<DbQueryResponse | null>(null);
  const [dataLoading, setDataLoading] = useState(false);
  const [dataError, setDataError] = useState<string | null>(null);

  const [schemaResult, setSchemaResult] = useState<DbSchemaResponse | null>(null);
  const [schemaLoading, setSchemaLoading] = useState(false);
  const [schemaError, setSchemaError] = useState<string | null>(null);

  // SQL 查询器
  const [sqlText, setSqlText] = useState("SELECT 1 AS ok;");
  const [sqlResult, setSqlResult] = useState<DbQueryResponse | null>(null);
  const [sqlLoading, setSqlLoading] = useState(false);
  const [sqlError, setSqlError] = useState<string | null>(null);
  const [pendingConfirm, setPendingConfirm] = useState<{
    kind: "write" | "dangerous";
    sql: string;
    message: string;
  } | null>(null);

  // 新建/编辑连接弹窗 & 状态提示
  const [editorOpen, setEditorOpen] = useState(false);
  const [editingId, setEditingId] = useState<string | null>(null);
  const [form, setForm] = useState<UpsertDatabaseRequest>(blankForm());
  const [saving, setSaving] = useState(false);
  const [testingId, setTestingId] = useState<string | null>(null);
  const [notice, setNotice] = useState<{ text: string; error?: boolean } | null>(null);
  const [revealedPw, setRevealedPw] = useState<{ name: string; password: string } | null>(null);

  const showNotice = (text: string, error = false) => {
    setNotice({ text, error });
  };

  useEffect(() => {
    if (!notice) return;
    const t = window.setTimeout(() => setNotice(null), 4200);
    return () => window.clearTimeout(t);
  }, [notice]);

  const loadAll = async () => {
    try {
      const [dbList, srvList] = await Promise.all([
        ipc.listDatabases(),
        ipc.serverAction<ServerConnection[]>("list").catch(() => []),
      ]);
      setDbs(dbList);
      setServers(Array.isArray(srvList) ? srvList : []);
      if (selectedDbId && !dbList.some((d) => d.id === selectedDbId)) {
        setSelectedDbId(dbList[0]?.id ?? null);
      } else if (!selectedDbId && dbList.length > 0) {
        setSelectedDbId(dbList[0].id);
      }
    } catch (e) {
      showNotice(`加载数据库连接失败：${e}`, true);
    }
  };

  useEffect(() => {
    void loadAll();
    let u1: (() => void) | undefined;
    let u2: (() => void) | undefined;
    onEvent("databases-changed", () => void loadAll()).then((u) => (u1 = u));
    onEvent("servers-changed", () => void loadAll()).then((u) => (u2 = u));
    return () => {
      u1?.();
      u2?.();
    };
  }, []);

  const selectedDb = useMemo(
    () => dbs.find((d) => d.id === selectedDbId) ?? null,
    [dbs, selectedDbId]
  );

  const filteredDbs = useMemo(() => {
    if (envFilter === "all") return dbs;
    return dbs.filter((d) => d.env === envFilter);
  }, [dbs, envFilter]);

  const currentTables = selectedDbId ? tablesByDb[selectedDbId]?.tables ?? [] : [];
  const filteredTables = useMemo(() => {
    const q = tableSearch.trim().toLowerCase();
    if (!q) return currentTables;
    return currentTables.filter(
      (t) => t.name.toLowerCase().includes(q) || t.comment.toLowerCase().includes(q)
    );
  }, [currentTables, tableSearch]);

  const loadTablesFor = async (dbId: string) => {
    setTablesLoading(true);
    setTablesError(null);
    try {
      const res = await ipc.listDatabaseTables(dbId);
      setTablesByDb((prev) => ({ ...prev, [dbId]: res }));
    } catch (e) {
      setTablesError(String(e));
    } finally {
      setTablesLoading(false);
    }
  };

  const selectConnection = (db: DatabaseProfileSummary) => {
    setSelectedDbId(db.id);
    setSelectedTable(null);
    setDataResult(null);
    setSchemaResult(null);
    setTablesError(null);
    if (!tablesByDb[db.id]) {
      void loadTablesFor(db.id);
    }
  };

  const loadTableData = async (dbId: string, tbl: DbTableInfo, page = 0, size = pageSize) => {
    setDataLoading(true);
    setDataError(null);
    try {
      const res = await ipc.browseDatabaseTable(dbId, tbl.name, {
        schema: tbl.schema,
        limit: size,
        offset: page * size,
      });
      setDataResult(res);
    } catch (e) {
      setDataError(String(e));
    } finally {
      setDataLoading(false);
    }
  };

  const loadTableSchema = async (dbId: string, tbl: DbTableInfo) => {
    setSchemaLoading(true);
    setSchemaError(null);
    try {
      const res = await ipc.getDatabaseTableSchema(dbId, tbl.name, tbl.schema);
      setSchemaResult(res);
    } catch (e) {
      setSchemaError(String(e));
    } finally {
      setSchemaLoading(false);
    }
  };

  const handleSelectTable = (tbl: DbTableInfo) => {
    if (!selectedDbId) return;
    setSelectedTable(tbl);
    setPageIndex(0);
    if (rightView === "sql") {
      setRightView("data");
    }
    void loadTableData(selectedDbId, tbl, 0, pageSize);
    void loadTableSchema(selectedDbId, tbl);
  };

  const runSql = async (allowWrite = false, allowDangerous = false, overrideSql?: string) => {
    if (!selectedDbId) {
      showNotice("请先在左侧选择一个数据库连接", true);
      return;
    }
    const sql = (overrideSql ?? sqlText).trim();
    if (!sql) return;
    setSqlLoading(true);
    setSqlError(null);
    try {
      const res = await ipc.executeDatabaseSql(selectedDbId, {
        sql,
        max_rows: 500,
        timeout_secs: 30,
        allow_write: allowWrite,
        allow_dangerous: allowDangerous,
      });
      setSqlResult(res);
      setPendingConfirm(null);
    } catch (e) {
      const msg = String(e);
      if (msg.includes("DANGEROUS_CONFIRM_REQUIRED")) {
        setPendingConfirm({
          kind: "dangerous",
          sql,
          message: msg.replace("DANGEROUS_CONFIRM_REQUIRED:", "").trim(),
        });
      } else if (msg.includes("WRITE_CONFIRM_REQUIRED")) {
        setPendingConfirm({
          kind: "write",
          sql,
          message: msg.replace("WRITE_CONFIRM_REQUIRED:", "").trim(),
        });
      } else {
        setSqlError(msg);
      }
    } finally {
      setSqlLoading(false);
    }
  };

  const openCreateModal = () => {
    setEditingId(null);
    setForm(blankForm());
    setEditorOpen(true);
  };

  const openEditModal = (db: DatabaseProfileSummary) => {
    setEditingId(db.id);
    setForm({
      name: db.name,
      db_type: db.db_type,
      env: db.env,
      group: db.group,
      host: db.host,
      port: db.port,
      database: db.database,
      username: db.username,
      ssl_mode: db.ssl_mode,
      ssh_server_id: db.ssh_server_id ?? null,
      read_only: db.read_only,
      note: db.note,
      password: null, // 编辑留空保留原密码
    });
    setEditorOpen(true);
  };

  const handleSave = async () => {
    if (!form.host.trim() || !form.username.trim()) {
      showNotice("主机地址和用户名不能为空", true);
      return;
    }
    setSaving(true);
    try {
      if (editingId) {
        const updated = await ipc.updateDatabase(editingId, form);
        showNotice(`已更新数据库连接「${updated.name}」`);
      } else {
        const created = await ipc.createDatabase(form);
        setSelectedDbId(created.id);
        showNotice(`已创建数据库连接「${created.name}」`);
      }
      setEditorOpen(false);
      await loadAll();
    } catch (e) {
      showNotice(`保存失败：${e}`, true);
    } finally {
      setSaving(false);
    }
  };

  const handleDelete = async (db: DatabaseProfileSummary) => {
    const ok = await confirm(`确定删除数据库连接「${db.name}」吗？（不会影响远程数据库数据）`, {
      title: "删除数据库连接",
      kind: "warning",
    });
    if (!ok) return;
    try {
      await ipc.deleteDatabase(db.id);
      showNotice(`已删除「${db.name}」`);
      await loadAll();
    } catch (e) {
      showNotice(`删除失败：${e}`, true);
    }
  };

  const handleTest = async (db: DatabaseProfileSummary) => {
    setTestingId(db.id);
    try {
      const res = await ipc.testDatabaseConnection(db.id);
      if (res.ok) {
        showNotice(`${db.name}：${res.message}`);
      } else {
        showNotice(`${db.name} 连接失败：${res.message}`, true);
      }
    } catch (e) {
      showNotice(`测试连接异常：${e}`, true);
    } finally {
      setTestingId(null);
    }
  };

  const handleRevealPassword = async (db: DatabaseProfileSummary) => {
    try {
      const pw = await ipc.getDatabasePassword(db.id);
      setRevealedPw({ name: db.name, password: pw || "(未设置密码)" });
    } catch (e) {
      showNotice(`读取密码失败：${e}`, true);
    }
  };

  const copyText = (text: string) => {
    navigator.clipboard?.writeText(text).then(() => showNotice("已复制到剪贴板"));
  };

  const serverNameOf = (id?: string | null) => {
    if (!id) return "";
    return servers.find((s) => s.id === id)?.name ?? id.slice(0, 8);
  };

  return (
    <div className="flex h-full min-h-0 flex-col gap-3">
      {/* 顶部工具栏 */}
      <div className="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-slate-200 bg-white px-4 py-2.5">
        <div className="flex items-center gap-3">
          <div className="text-sm font-semibold text-slate-800">数据库管理</div>
          <span className="text-xs text-slate-400">MySQL / PostgreSQL · 支持 SSH 隧道与云端同步</span>
          <div className="ml-2 flex items-center gap-1">
            {["all", "prod", "staging", "dev"].map((env) => (
              <button
                key={env}
                onClick={() => setEnvFilter(env)}
                className={`rounded-md px-2 py-1 text-xs transition ${
                  envFilter === env
                    ? "bg-amber-100 font-medium text-amber-900"
                    : "text-slate-500 hover:bg-slate-100"
                }`}
              >
                {env === "all" ? `全部 (${dbs.length})` : env}
              </button>
            ))}
          </div>
        </div>
        <div className="flex items-center gap-2">
          {selectedDb && (
            <button
              onClick={() => {
                setRightView("sql");
                if (selectedTable) {
                  const q =
                    selectedDb.db_type === "postgres"
                      ? `SELECT * FROM "${selectedTable.schema}"."${selectedTable.name}" LIMIT 50;`
                      : `SELECT * FROM \`${selectedTable.name}\` LIMIT 50;`;
                  setSqlText(q);
                }
              }}
              className="rounded-lg border border-amber-300 bg-amber-50 px-3 py-1.5 text-xs font-medium text-amber-900 hover:bg-amber-100"
            >
              新建 SQL 查询
            </button>
          )}
          <button
            onClick={() => void loadAll()}
            className="rounded-lg border border-slate-200 px-2.5 py-1.5 text-xs text-slate-600 hover:bg-slate-50"
          >
            刷新
          </button>
          <button
            onClick={openCreateModal}
            className="inline-flex items-center gap-1 rounded-lg bg-amber-600 px-3 py-1.5 text-xs font-medium text-white hover:bg-amber-700"
          >
            <Icon name="plus" className="h-3.5 w-3.5" />
            新建连接
          </button>
        </div>
      </div>

      {notice && (
        <div
          className={`rounded-lg border px-3 py-2 text-xs ${
            notice.error
              ? "border-red-200 bg-red-50 text-red-700"
              : "border-emerald-200 bg-emerald-50 text-emerald-700"
          }`}
        >
          {notice.text}
        </div>
      )}

      {/* 主体：左对象树 + 右工作区（Navicat 风格） */}
      <div className="flex min-h-0 flex-1 gap-3">
        {/* 左侧连接与表浏览器 */}
        <div className="flex w-72 shrink-0 flex-col overflow-hidden rounded-xl border border-slate-200 bg-white">
          <div className="border-b border-slate-100 px-3 py-2 text-xs font-medium text-slate-500">
            连接列表（{filteredDbs.length}）
          </div>
          <div className="max-h-60 space-y-1.5 overflow-y-auto border-b border-slate-100 p-2">
            {filteredDbs.length === 0 ? (
              <div className="py-6 text-center text-xs text-slate-400">
                暂无数据库连接，点击右上角「新建连接」添加
              </div>
            ) : (
              filteredDbs.map((db) => {
                const active = db.id === selectedDbId;
                return (
                  <div
                    key={db.id}
                    onClick={() => selectConnection(db)}
                    className={`cursor-pointer rounded-lg border p-2.5 transition ${
                      active
                        ? "border-amber-400 bg-amber-50/70"
                        : "border-slate-200 hover:border-amber-300 hover:bg-slate-50"
                    }`}
                  >
                    <div className="flex items-center justify-between gap-1">
                      <div className="truncate text-xs font-semibold text-slate-800">{db.name}</div>
                      <span
                        className={`shrink-0 rounded border px-1.5 py-0.5 text-[10px] font-medium ${
                          ENV_BADGE[db.env] ?? "border-slate-200 bg-slate-50 text-slate-600"
                        }`}
                      >
                        {db.env}
                      </span>
                    </div>
                    <div className="mt-1 flex flex-wrap items-center gap-1 text-[11px] text-slate-500">
                      <span className="rounded bg-slate-100 px-1 py-0.5 font-mono text-[10px] uppercase text-slate-700">
                        {db.db_type}
                      </span>
                      <span className="truncate">
                        {db.host}:{db.port}
                        {db.database ? `/${db.database}` : ""}
                      </span>
                    </div>
                    <div className="mt-1 flex flex-wrap items-center gap-1 text-[10px]">
                      {db.ssh_server_id && (
                        <span className="rounded bg-sky-50 px-1.5 py-0.5 text-sky-700">
                          SSH: {serverNameOf(db.ssh_server_id)}
                        </span>
                      )}
                      {db.read_only && (
                        <span className="rounded bg-rose-50 px-1.5 py-0.5 text-rose-700">只读保护</span>
                      )}
                    </div>
                    {active && (
                      <div
                        className="mt-2 flex flex-wrap items-center gap-1 border-t border-amber-200/70 pt-2"
                        onClick={(e) => e.stopPropagation()}
                      >
                        <button
                          onClick={() => void handleTest(db)}
                          disabled={testingId === db.id}
                          className="rounded border border-slate-200 bg-white px-2 py-0.5 text-[11px] text-slate-700 hover:bg-slate-50"
                        >
                          {testingId === db.id ? "测试中..." : "测试"}
                        </button>
                        <button
                          onClick={() => void loadTablesFor(db.id)}
                          className="rounded border border-slate-200 bg-white px-2 py-0.5 text-[11px] text-slate-700 hover:bg-slate-50"
                        >
                          刷表
                        </button>
                        <button
                          onClick={() => openEditModal(db)}
                          className="rounded border border-slate-200 bg-white px-2 py-0.5 text-[11px] text-slate-700 hover:bg-slate-50"
                        >
                          编辑
                        </button>
                        <button
                          onClick={() => void handleRevealPassword(db)}
                          className="rounded border border-slate-200 bg-white px-2 py-0.5 text-[11px] text-slate-700 hover:bg-slate-50"
                        >
                          密码
                        </button>
                        <button
                          onClick={() => void handleDelete(db)}
                          className="rounded border border-red-200 bg-white px-2 py-0.5 text-[11px] text-red-600 hover:bg-red-50"
                        >
                          删除
                        </button>
                      </div>
                    )}
                  </div>
                );
              })
            )}
          </div>

          {/* 左侧下半区：当前连接的表/视图列表 */}
          <div className="flex min-h-0 flex-1 flex-col">
            <div className="flex items-center justify-between gap-2 border-b border-slate-100 px-3 py-2">
              <span className="text-xs font-medium text-slate-600">
                表与视图 {selectedDbId && tablesByDb[selectedDbId] ? `(${currentTables.length})` : ""}
              </span>
              {selectedDb && (
                <button
                  onClick={() => void loadTablesFor(selectedDb.id)}
                  disabled={tablesLoading}
                  className="text-[11px] text-amber-700 hover:underline"
                >
                  {tablesLoading ? "加载中..." : "刷新"}
                </button>
              )}
            </div>
            <div className="p-2 pb-1">
              <input
                value={tableSearch}
                onChange={(e) => setTableSearch(e.target.value)}
                placeholder="筛选表名或注释..."
                className="w-full rounded-md border border-slate-200 px-2.5 py-1 text-xs focus:border-amber-400 focus:outline-none"
              />
            </div>
            <div className="flex-1 overflow-y-auto p-1.5">
              {tablesError ? (
                <div className="rounded-lg bg-red-50 p-2.5 text-xs text-red-700">{tablesError}</div>
              ) : !selectedDb ? (
                <div className="py-8 text-center text-xs text-slate-400">请选择左侧数据库连接</div>
              ) : tablesLoading && currentTables.length === 0 ? (
                <div className="py-8 text-center text-xs text-slate-400">正在拉取表列表...</div>
              ) : filteredTables.length === 0 ? (
                <div className="py-8 text-center text-xs text-slate-400">无匹配表</div>
              ) : (
                filteredTables.map((tbl) => {
                  const isSel =
                    selectedTable?.name === tbl.name && selectedTable?.schema === tbl.schema;
                  return (
                    <button
                      key={`${tbl.schema}.${tbl.name}`}
                      onClick={() => handleSelectTable(tbl)}
                      className={`mb-0.5 flex w-full items-center justify-between rounded-md px-2.5 py-1.5 text-left text-xs transition ${
                        isSel
                          ? "bg-amber-100 font-medium text-amber-950"
                          : "text-slate-700 hover:bg-slate-100"
                      }`}
                    >
                      <div className="min-w-0 flex-1">
                        <div className="truncate font-mono text-[12px]">{tbl.name}</div>
                        {tbl.comment && (
                          <div className="truncate text-[10px] text-slate-400">{tbl.comment}</div>
                        )}
                      </div>
                      {tbl.row_estimate !== null && tbl.row_estimate !== undefined && (
                        <span className="ml-2 shrink-0 text-[10px] text-slate-400">
                          ~{tbl.row_estimate}
                        </span>
                      )}
                    </button>
                  );
                })
              )}
            </div>
          </div>
        </div>

        {/* 右侧 Navicat 工作区 */}
        <div className="flex min-w-0 flex-1 flex-col overflow-hidden rounded-xl border border-slate-200 bg-white">
          {/* 右侧顶部 Tab 切换 */}
          <div className="flex items-center justify-between border-b border-slate-200 px-3 py-2">
            <div className="flex items-center gap-1">
              {(
                [
                  ["data", "表数据"],
                  ["schema", "表结构"],
                  ["sql", "SQL 查询"],
                ] as const
              ).map(([key, label]) => (
                <button
                  key={key}
                  onClick={() => setRightView(key)}
                  className={`rounded-lg px-3 py-1.5 text-xs font-medium transition ${
                    rightView === key
                      ? "bg-amber-100 text-amber-950"
                      : "text-slate-600 hover:bg-slate-100"
                  }`}
                >
                  {label}
                </button>
              ))}
              {selectedTable && rightView !== "sql" && (
                <span className="ml-2 rounded bg-slate-100 px-2 py-0.5 font-mono text-xs text-slate-700">
                  {selectedTable.schema}.{selectedTable.name}
                </span>
              )}
            </div>
            {selectedDb && (
              <div className="text-xs text-slate-500">
                当前连接：<span className="font-medium text-slate-700">{selectedDb.name}</span>
              </div>
            )}
          </div>

          {/* 视图 1：表数据分页浏览 */}
          {rightView === "data" && (
            <div className="flex min-h-0 flex-1 flex-col">
              {!selectedTable ? (
                <div className="flex flex-1 flex-col items-center justify-center gap-2 text-xs text-slate-400">
                  <div>点击左侧任意表名即可分页浏览数据与表结构</div>
                  {selectedDb && (
                    <button
                      onClick={() => setRightView("sql")}
                      className="rounded-lg border border-amber-300 bg-amber-50 px-3 py-1.5 text-xs text-amber-900 hover:bg-amber-100"
                    >
                      或直接打开 SQL 查询器
                    </button>
                  )}
                </div>
              ) : (
                <>
                  <div className="flex items-center justify-between border-b border-slate-100 bg-slate-50/60 px-3 py-1.5 text-xs">
                    <div className="flex items-center gap-2">
                      <button
                        disabled={pageIndex === 0 || dataLoading}
                        onClick={() => {
                          const p = Math.max(0, pageIndex - 1);
                          setPageIndex(p);
                          if (selectedDbId) void loadTableData(selectedDbId, selectedTable, p, pageSize);
                        }}
                        className="rounded border border-slate-200 bg-white px-2 py-0.5 disabled:opacity-40"
                      >
                        上一页
                      </button>
                      <span className="text-slate-600">第 {pageIndex + 1} 页</span>
                      <button
                        disabled={dataLoading || (dataResult ? dataResult.rows.length < pageSize : false)}
                        onClick={() => {
                          const p = pageIndex + 1;
                          setPageIndex(p);
                          if (selectedDbId) void loadTableData(selectedDbId, selectedTable, p, pageSize);
                        }}
                        className="rounded border border-slate-200 bg-white px-2 py-0.5 disabled:opacity-40"
                      >
                        下一页
                      </button>
                      <select
                        value={pageSize}
                        onChange={(e) => {
                          const sz = Number(e.target.value);
                          setPageSize(sz);
                          setPageIndex(0);
                          if (selectedDbId) void loadTableData(selectedDbId, selectedTable, 0, sz);
                        }}
                        className="rounded border border-slate-200 bg-white px-1.5 py-0.5 text-xs"
                      >
                        {[50, 100, 200].map((n) => (
                          <option key={n} value={n}>
                            每页 {n} 行
                          </option>
                        ))}
                      </select>
                      <button
                        onClick={() => {
                          if (selectedDbId) void loadTableData(selectedDbId, selectedTable, pageIndex, pageSize);
                        }}
                        className="rounded border border-slate-200 bg-white px-2 py-0.5 text-slate-700 hover:bg-slate-50"
                      >
                        刷新
                      </button>
                    </div>
                    {dataResult && (
                      <span className="text-slate-500">
                        共 {dataResult.rows.length} 行 · {dataResult.elapsed_ms}ms
                      </span>
                    )}
                  </div>
                  {dataError ? (
                    <div className="m-3 rounded-lg border border-red-200 bg-red-50 p-3 text-xs text-red-700">
                      {dataError}
                    </div>
                  ) : dataLoading ? (
                    <div className="flex flex-1 items-center justify-center text-xs text-slate-400">
                      正在查询表数据...
                    </div>
                  ) : (
                    <ResultGrid result={dataResult} onCopyCell={copyText} />
                  )}
                </>
              )}
            </div>
          )}

          {/* 视图 2：表结构与索引 */}
          {rightView === "schema" && (
            <div className="flex min-h-0 flex-1 flex-col overflow-y-auto p-3">
              {!selectedTable ? (
                <div className="flex flex-1 items-center justify-center text-xs text-slate-400">
                  请先在左侧选择一张表
                </div>
              ) : schemaError ? (
                <div className="rounded-lg border border-red-200 bg-red-50 p-3 text-xs text-red-700">
                  {schemaError}
                </div>
              ) : schemaLoading || !schemaResult ? (
                <div className="flex flex-1 items-center justify-center text-xs text-slate-400">
                  正在加载表结构...
                </div>
              ) : (
                <div className="space-y-4">
                  <div>
                    <div className="mb-1.5 text-xs font-semibold text-slate-700">
                      字段列表（{schemaResult.columns.length}）
                    </div>
                    <div className="overflow-x-auto rounded-lg border border-slate-200">
                      <table className="w-full border-collapse text-left text-xs">
                        <thead className="bg-slate-50 text-slate-600">
                          <tr>
                            <th className="border-b border-slate-200 px-3 py-2">字段名</th>
                            <th className="border-b border-slate-200 px-3 py-2">类型</th>
                            <th className="border-b border-slate-200 px-3 py-2">主键</th>
                            <th className="border-b border-slate-200 px-3 py-2">允许 NULL</th>
                            <th className="border-b border-slate-200 px-3 py-2">默认值</th>
                            <th className="border-b border-slate-200 px-3 py-2">注释</th>
                          </tr>
                        </thead>
                        <tbody>
                          {schemaResult.columns.map((c) => (
                            <tr key={c.name} className="border-b border-slate-100 hover:bg-amber-50/40">
                              <td className="px-3 py-1.5 font-mono font-medium text-slate-800">{c.name}</td>
                              <td className="px-3 py-1.5 font-mono text-slate-600">{c.data_type}</td>
                              <td className="px-3 py-1.5">
                                {c.is_primary_key && (
                                  <span className="rounded bg-amber-100 px-1.5 py-0.5 text-[10px] font-semibold text-amber-900">
                                    PK
                                  </span>
                                )}
                              </td>
                              <td className="px-3 py-1.5 text-slate-500">{c.nullable ? "YES" : "NO"}</td>
                              <td className="px-3 py-1.5 font-mono text-slate-500">
                                {c.default_value ?? <span className="italic text-slate-300">NULL</span>}
                              </td>
                              <td className="px-3 py-1.5 text-slate-600">{c.comment}</td>
                            </tr>
                          ))}
                        </tbody>
                      </table>
                    </div>
                  </div>
                  <div>
                    <div className="mb-1.5 text-xs font-semibold text-slate-700">
                      索引列表（{schemaResult.indexes.length}）
                    </div>
                    <div className="overflow-x-auto rounded-lg border border-slate-200">
                      <table className="w-full border-collapse text-left text-xs">
                        <thead className="bg-slate-50 text-slate-600">
                          <tr>
                            <th className="border-b border-slate-200 px-3 py-2">索引名</th>
                            <th className="border-b border-slate-200 px-3 py-2">唯一</th>
                            <th className="border-b border-slate-200 px-3 py-2">包含字段</th>
                          </tr>
                        </thead>
                        <tbody>
                          {schemaResult.indexes.map((idx) => (
                            <tr key={idx.name} className="border-b border-slate-100">
                              <td className="px-3 py-1.5 font-mono text-slate-800">{idx.name}</td>
                              <td className="px-3 py-1.5">{idx.unique ? "UNIQUE" : "-"}</td>
                              <td className="px-3 py-1.5 font-mono text-slate-600">
                                {idx.columns.join(", ")}
                              </td>
                            </tr>
                          ))}
                        </tbody>
                      </table>
                    </div>
                  </div>
                </div>
              )}
            </div>
          )}

          {/* 视图 3：SQL 查询器 */}
          {rightView === "sql" && (
            <div className="flex min-h-0 flex-1 flex-col">
              <div className="flex flex-col border-b border-slate-200 p-3">
                <div className="mb-2 flex items-center justify-between gap-2">
                  <div className="flex items-center gap-1.5">
                    <button
                      onClick={() => void runSql(false, false)}
                      disabled={sqlLoading || !selectedDb}
                      className="rounded-lg bg-amber-600 px-3 py-1 text-xs font-medium text-white hover:bg-amber-700 disabled:opacity-40"
                    >
                      {sqlLoading ? "执行中..." : "运行 SQL (Ctrl+Enter)"}
                    </button>
                    <button
                      onClick={() =>
                        setSqlText(
                          selectedDb?.db_type === "postgres"
                            ? "SELECT current_database(), version();"
                            : "SHOW TABLES;"
                        )
                      }
                      className="rounded border border-slate-200 px-2 py-1 text-xs text-slate-600 hover:bg-slate-50"
                    >
                      示例查询
                    </button>
                  </div>
                  {sqlResult && (
                    <span className="text-xs text-slate-500">
                      {sqlResult.columns.length > 0
                        ? `返回 ${sqlResult.rows.length} 行${sqlResult.truncated ? "（已截断）" : ""}`
                        : `影响 ${sqlResult.rows_affected} 行`}{" "}
                      · {sqlResult.elapsed_ms}ms
                    </span>
                  )}
                </div>
                <textarea
                  value={sqlText}
                  onChange={(e) => setSqlText(e.target.value)}
                  onKeyDown={(e) => {
                    if ((e.ctrlKey || e.metaKey) && e.key === "Enter") {
                      e.preventDefault();
                      void runSql(false, false);
                    }
                  }}
                  rows={6}
                  placeholder="输入 SQL，按 Ctrl+Enter 执行..."
                  className="w-full resize-y rounded-lg border border-slate-200 bg-slate-50/40 p-2.5 font-mono text-xs text-slate-800 focus:border-amber-400 focus:bg-white focus:outline-none"
                />
              </div>
              <div className="flex min-h-0 flex-1 flex-col">
                {sqlError ? (
                  <div className="m-3 rounded-lg border border-red-200 bg-red-50 p-3 text-xs text-red-700">
                    {sqlError}
                  </div>
                ) : sqlResult ? (
                  sqlResult.columns.length > 0 ? (
                    <ResultGrid result={sqlResult} onCopyCell={copyText} />
                  ) : (
                    <div className="m-3 rounded-lg border border-emerald-200 bg-emerald-50 p-3 text-xs text-emerald-800">
                      执行成功，影响行数：{sqlResult.rows_affected}（耗时 {sqlResult.elapsed_ms}ms）
                    </div>
                  )
                ) : (
                  <div className="flex flex-1 items-center justify-center text-xs text-slate-400">
                    在上方输入 SQL 并按 Ctrl+Enter 运行
                  </div>
                )}
              </div>
            </div>
          )}
        </div>
      </div>

      {/* 写操作 / 高危 SQL 二次确认弹窗 */}
      {pendingConfirm && (
        <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/40 p-4">
          <div className="w-full max-w-lg rounded-xl border border-slate-200 bg-white p-5 shadow-xl">
            <div className="text-sm font-semibold text-red-700">
              {pendingConfirm.kind === "dangerous" ? "高危 SQL 二次确认" : "写操作 SQL 确认"}
            </div>
            <p className="mt-1.5 text-xs text-slate-600">{pendingConfirm.message}</p>
            <pre className="mt-3 max-h-48 overflow-auto rounded-lg border border-slate-200 bg-slate-50 p-2.5 font-mono text-xs text-slate-800">
              {pendingConfirm.sql}
            </pre>
            <div className="mt-4 flex justify-end gap-2">
              <button
                onClick={() => setPendingConfirm(null)}
                className="rounded-lg border border-slate-200 px-3 py-1.5 text-xs text-slate-600 hover:bg-slate-50"
              >
                取消
              </button>
              <button
                onClick={() =>
                  void runSql(
                    true,
                    pendingConfirm.kind === "dangerous",
                    pendingConfirm.sql
                  )
                }
                className={`rounded-lg px-3 py-1.5 text-xs font-medium text-white ${
                  pendingConfirm.kind === "dangerous"
                    ? "bg-red-600 hover:bg-red-700"
                    : "bg-amber-600 hover:bg-amber-700"
                }`}
              >
                确认执行
              </button>
            </div>
          </div>
        </div>
      )}

      {/* 查看密码弹窗 */}
      {revealedPw && (
        <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/40 p-4">
          <div className="w-full max-w-sm rounded-xl border border-slate-200 bg-white p-5 shadow-xl">
            <div className="text-sm font-semibold text-slate-800">数据库密码 · {revealedPw.name}</div>
            <div className="mt-3 rounded-lg border border-slate-200 bg-slate-50 p-2.5 font-mono text-xs break-all text-slate-800">
              {revealedPw.password}
            </div>
            <div className="mt-4 flex justify-end gap-2">
              <button
                onClick={() => copyText(revealedPw.password)}
                className="rounded-lg border border-amber-300 bg-amber-50 px-3 py-1.5 text-xs text-amber-900"
              >
                复制
              </button>
              <button
                onClick={() => setRevealedPw(null)}
                className="rounded-lg border border-slate-200 px-3 py-1.5 text-xs text-slate-600"
              >
                关闭
              </button>
            </div>
          </div>
        </div>
      )}

      {/* 新建 / 编辑连接弹窗 */}
      {editorOpen && (
        <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/40 p-4">
          <div className="max-h-[90vh] w-full max-w-xl overflow-y-auto rounded-xl border border-slate-200 bg-white p-5 shadow-xl">
            <div className="text-sm font-semibold text-slate-800">
              {editingId ? "编辑数据库连接" : "新建数据库连接"}
            </div>
            <div className="mt-4 grid grid-cols-2 gap-3 text-xs">
              <label className="col-span-2 flex flex-col gap-1">
                <span className="text-slate-600">连接名称</span>
                <input
                  value={form.name}
                  onChange={(e) => setForm({ ...form, name: e.target.value })}
                  placeholder="例如：线上订单主库"
                  className="rounded-lg border border-slate-200 px-2.5 py-1.5 focus:border-amber-400 focus:outline-none"
                />
              </label>
              <label className="flex flex-col gap-1">
                <span className="text-slate-600">数据库类型</span>
                <select
                  value={form.db_type}
                  onChange={(e) => {
                    const nextType = e.target.value;
                    const defaultPort = nextType === "postgres" ? 5432 : 3306;
                    setForm({
                      ...form,
                      db_type: nextType,
                      port: form.port === 3306 || form.port === 5432 ? defaultPort : form.port,
                    });
                  }}
                  className="rounded-lg border border-slate-200 px-2.5 py-1.5"
                >
                  <option value="mysql">MySQL / MariaDB</option>
                  <option value="postgres">PostgreSQL</option>
                </select>
              </label>
              <label className="flex flex-col gap-1">
                <span className="text-slate-600">环境标签</span>
                <select
                  value={form.env}
                  onChange={(e) => setForm({ ...form, env: e.target.value })}
                  className="rounded-lg border border-slate-200 px-2.5 py-1.5"
                >
                  <option value="dev">dev（开发）</option>
                  <option value="staging">staging（测试/预发）</option>
                  <option value="prod">prod（生产）</option>
                </select>
              </label>
              <label className="flex flex-col gap-1">
                <span className="text-slate-600">主机地址 *</span>
                <input
                  value={form.host}
                  onChange={(e) => setForm({ ...form, host: e.target.value })}
                  placeholder="127.0.0.1 或内网 IP"
                  className="rounded-lg border border-slate-200 px-2.5 py-1.5"
                />
              </label>
              <label className="flex flex-col gap-1">
                <span className="text-slate-600">端口 *</span>
                <input
                  type="number"
                  value={form.port}
                  onChange={(e) => setForm({ ...form, port: Number(e.target.value) || 3306 })}
                  className="rounded-lg border border-slate-200 px-2.5 py-1.5"
                />
              </label>
              <label className="flex flex-col gap-1">
                <span className="text-slate-600">默认数据库名</span>
                <input
                  value={form.database}
                  onChange={(e) => setForm({ ...form, database: e.target.value })}
                  placeholder="例如：orders"
                  className="rounded-lg border border-slate-200 px-2.5 py-1.5"
                />
              </label>
              <label className="flex flex-col gap-1">
                <span className="text-slate-600">SSL 模式</span>
                <select
                  value={form.ssl_mode}
                  onChange={(e) => setForm({ ...form, ssl_mode: e.target.value })}
                  className="rounded-lg border border-slate-200 px-2.5 py-1.5"
                >
                  <option value="preferred">preferred（优先）</option>
                  <option value="disabled">disabled（关闭）</option>
                  <option value="required">required（强制）</option>
                </select>
              </label>
              <label className="flex flex-col gap-1">
                <span className="text-slate-600">用户名 *</span>
                <input
                  value={form.username}
                  onChange={(e) => setForm({ ...form, username: e.target.value })}
                  className="rounded-lg border border-slate-200 px-2.5 py-1.5"
                />
              </label>
              <label className="flex flex-col gap-1">
                <span className="text-slate-600">
                  密码 {editingId ? "（留空保留原密码）" : ""}
                </span>
                <input
                  type="password"
                  value={form.password ?? ""}
                  onChange={(e) => setForm({ ...form, password: e.target.value })}
                  placeholder={editingId ? "不修改请留空" : "输入密码"}
                  className="rounded-lg border border-slate-200 px-2.5 py-1.5"
                />
              </label>
              <label className="col-span-2 flex flex-col gap-1">
                <span className="text-slate-600">SSH 隧道（可选，用于连接内网/仅本地监听的数据库）</span>
                <select
                  value={form.ssh_server_id ?? ""}
                  onChange={(e) =>
                    setForm({ ...form, ssh_server_id: e.target.value ? e.target.value : null })
                  }
                  className="rounded-lg border border-slate-200 px-2.5 py-1.5"
                >
                  <option value="">不使用 SSH 隧道（直接连接）</option>
                  {servers.map((s) => (
                    <option key={s.id} value={s.id}>
                      {s.name} ({s.username}@{s.host}:{s.port})
                    </option>
                  ))}
                </select>
              </label>
              <label className="col-span-2 flex items-center gap-2 pt-1">
                <input
                  type="checkbox"
                  checked={form.read_only}
                  onChange={(e) => setForm({ ...form, read_only: e.target.checked })}
                />
                <span className="text-slate-700">
                  开启只读保护（推荐生产库开启：禁止任何 INSERT / UPDATE / DELETE / DDL）
                </span>
              </label>
              <label className="col-span-2 flex flex-col gap-1">
                <span className="text-slate-600">备注</span>
                <input
                  value={form.note}
                  onChange={(e) => setForm({ ...form, note: e.target.value })}
                  placeholder="用途说明或注意事项"
                  className="rounded-lg border border-slate-200 px-2.5 py-1.5"
                />
              </label>
            </div>
            <div className="mt-5 flex justify-end gap-2">
              <button
                onClick={() => setEditorOpen(false)}
                className="rounded-lg border border-slate-200 px-3 py-1.5 text-xs text-slate-600 hover:bg-slate-50"
              >
                取消
              </button>
              <button
                onClick={() => void handleSave()}
                disabled={saving}
                className="rounded-lg bg-amber-600 px-4 py-1.5 text-xs font-medium text-white hover:bg-amber-700 disabled:opacity-40"
              >
                {saving ? "保存中..." : "保存"}
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}

function ResultGrid({
  result,
  onCopyCell,
}: {
  result: DbQueryResponse | null;
  onCopyCell: (text: string) => void;
}) {
  if (!result) return null;
  if (result.columns.length === 0) {
    return (
      <div className="flex flex-1 items-center justify-center text-xs text-slate-400">
        无返回列
      </div>
    );
  }
  return (
    <div className="min-h-0 flex-1 overflow-auto">
      <table className="w-full border-collapse text-left text-xs">
        <thead className="sticky top-0 z-10 bg-slate-50 text-slate-600 shadow-sm">
          <tr>
            <th className="w-10 border-b border-r border-slate-200 px-2 py-1.5 text-center text-[10px] text-slate-400">
              #
            </th>
            {result.columns.map((col) => (
              <th
                key={col}
                className="whitespace-nowrap border-b border-r border-slate-200 px-2.5 py-1.5 font-mono font-medium"
              >
                {col}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {result.rows.length === 0 ? (
            <tr>
              <td
                colSpan={result.columns.length + 1}
                className="py-8 text-center text-xs text-slate-400"
              >
                （0 行结果）
              </td>
            </tr>
          ) : (
            result.rows.map((row, rIdx) => (
              <tr key={rIdx} className="border-b border-slate-100 hover:bg-amber-50/50">
                <td className="border-r border-slate-100 px-2 py-1 text-center font-mono text-[10px] text-slate-400">
                  {rIdx + 1}
                </td>
                {row.map((cell, cIdx) => {
                  const isNull = cell === null || cell === undefined;
                  const text = formatCell(cell);
                  return (
                    <td
                      key={cIdx}
                      title={text}
                      onDoubleClick={() => onCopyCell(text)}
                      className={`max-w-[280px] cursor-pointer truncate border-r border-slate-100 px-2.5 py-1 font-mono ${
                        isNull ? "italic text-slate-300" : "text-slate-700"
                      }`}
                    >
                      {text}
                    </td>
                  );
                })}
              </tr>
            ))
          )}
        </tbody>
      </table>
    </div>
  );
}
