<script setup lang="ts">
import ErrorPanel from "../components/ErrorPanel.vue";
import { confirm as askConfirm } from "@tauri-apps/plugin-dialog";
import { computed, onMounted, ref, watch } from "vue";
import {
  api,
  classLabel,
  errorText,
  humanBytes,
  riskLabel,
  shortPath,
  thousands,
  type AgentListItem,
  type ApplyResult,
  type ClassBucket,
  type CleanOptions,
  type Plan,
  type PlanItem,
} from "../api";

const emit = defineEmits<{ (e: "navigate", tab: string): void }>();

const includeReview = ref(true);
const includeRunning = ref(false);
const minSizeMb = ref(0);
/// false = 移入隔离区（可还原）；true = 直接删除（不可还原）
const permanent = ref(false);

const agents = ref<AgentListItem[]>([]);
const uncovered = ref<string[]>([]);
const selectedAgents = ref<string[]>([]);

const planning = ref(false);
const applying = ref(false);
const err = ref("");
const plan = ref<Plan | null>(null);
const planId = ref("");
/// 本次范围的分类分布：计划为空时唯一能解释"为什么没东西可清"的依据
const scope = ref<ClassBucket[]>([]);
const selected = ref<Set<number>>(new Set());
const expanded = ref<string | null>(null);
const confirmed = ref(false);
const result = ref<ApplyResult | null>(null);

const nothingSelected = computed(() => selectedAgents.value.length === 0);

const options = computed<CleanOptions>(() => ({
  includeReview: includeReview.value,
  includeRunning: includeRunning.value,
  minSize: Math.max(0, Math.round(minSizeMb.value * 1024 * 1024)),
  agents: selectedAgents.value,
}));

type Group = {
  key: string;
  cls: string;
  risk: string;
  items: PlanItem[];
  bytes: number;
  /// 组里最新一条的修改时间（Unix 秒），没有就是 null
  latest: number | null;
};

/// 按规则分组。几千条明细平铺既卡又难选，分组后默认只渲染分组行。
const groups = computed<Group[]>(() => {
  if (!plan.value) return [];
  const map = new Map<string, Group>();
  for (const item of plan.value.items) {
    const key = item.rule_id ?? "(无规则)";
    let group = map.get(key);
    if (!group) {
      group = { key, cls: item.class, risk: item.risk, items: [], bytes: 0, latest: null };
      map.set(key, group);
    }
    group.items.push(item);
    group.bytes += item.bytes;
    if (item.mtime && (!group.latest || item.mtime > group.latest)) {
      group.latest = item.mtime;
    }
  }
  return [...map.values()].sort((a, b) => b.bytes - a.bytes);
});

const planBytes = computed(() =>
  plan.value ? plan.value.items.reduce((a, b) => a + b.bytes, 0) : 0
);

const scopeFiles = computed(() => scope.value.reduce((a, b) => a + b.files, 0));
const scopeBytes = computed(() => scope.value.reduce((a, b) => a + b.bytes, 0));
/// 本次范围里"本来就能清"的那几类（空 = 一条都不该有）
const scopeActionable = computed(() =>
  scope.value.filter((s) => s.class === "ephemeral" || s.class === "product" || s.class === "workspace")
);
const scopeUnknown = computed(() => scope.value.filter((s) => s.class === "unknown"));

const selectedCount = computed(() => selected.value.size);

const selectedBytes = computed(() => {
  if (!plan.value) return 0;
  let sum = 0;
  for (const item of plan.value.items) {
    if (selected.value.has(item.index)) sum += item.bytes;
  }
  return sum;
});

/// 距今多久没动过。判断"这个 agent 还活着吗"，这个信号比探测命令行可靠得多：
/// 桌面端本来就没有 CLI，而程序一卸，目录就停在卸载那天。
function fmtAge(secs: number | null): string {
  if (!secs) return "-";
  const days = Math.floor((Date.now() / 1000 - secs) / 86400);
  if (days <= 0) return "今天";
  if (days < 30) return `${days} 天前`;
  if (days < 365) return `${Math.floor(days / 30)} 个月前`;
  return `${Math.floor(days / 365)} 年前`;
}

function exactDate(secs: number | null): string {
  return secs ? new Date(secs * 1000).toLocaleString("zh-CN") : "";
}

/// 一年没写入过：基本可以当作"这个 agent 不再用了"
function isStale(secs: number | null): boolean {
  if (!secs) return false;
  return Date.now() / 1000 - secs > 365 * 86400;
}

function groupState(group: Group): "all" | "none" | "part" {
  let hit = 0;
  for (const item of group.items) {
    if (selected.value.has(item.index)) hit++;
  }
  if (hit === 0) return "none";
  return hit === group.items.length ? "all" : "part";
}

function toggleGroup(group: Group) {
  const next = new Set(selected.value);
  if (groupState(group) === "all") {
    for (const item of group.items) next.delete(item.index);
  } else {
    for (const item of group.items) next.add(item.index);
  }
  selected.value = next;
}

function toggleItem(index: number) {
  const next = new Set(selected.value);
  if (next.has(index)) next.delete(index);
  else next.add(index);
  selected.value = next;
}

function selectAll() {
  selected.value = new Set(plan.value?.items.map((i) => i.index) ?? []);
}

function selectNone() {
  selected.value = new Set();
}

function invertSelection() {
  const next = new Set<number>();
  for (const item of plan.value?.items ?? []) {
    if (!selected.value.has(item.index)) next.add(item.index);
  }
  selected.value = next;
}

function selectLowRisk() {
  const next = new Set<number>();
  for (const item of plan.value?.items ?? []) {
    if (item.risk === "low") next.add(item.index);
  }
  selected.value = next;
}

async function loadAgents() {
  try {
    const list = await api.listAgents();
    agents.value = list.filter((a) => a.installed && a.hasRules);
    uncovered.value = list.filter((a) => a.installed && !a.hasRules).map((a) => a.name);
    // 默认空选：清理范围必须由用户显式指定，不替他做"全部"的决定
    selectedAgents.value = [];
  } catch (e) {
    err.value = errorText(e);
  }
}

onMounted(loadAgents);

// 切换处置方式时必须重新勾确认：否则"给隔离区打的勾"会顺带同意"永久删除"
watch(permanent, () => {
  confirmed.value = false;
});

// 筛选条件一变，旧计划连同勾选一起作废：下标只对同一份计划有效
watch(
  [includeReview, includeRunning, minSizeMb, selectedAgents],
  () => {
    if (plan.value) {
      plan.value = null;
      planId.value = "";
      selected.value = new Set();
      confirmed.value = false;
      scope.value = [];
    }
  },
  { deep: true }
);

async function makePlan() {
  planning.value = true;
  err.value = "";
  result.value = null;
  confirmed.value = false;
  try {
    const resp = await api.plan(options.value);
    plan.value = resp.plan;
    planId.value = resp.planId;
    scope.value = resp.scope ?? [];
    // 默认只勾「可直接清」的条目，需人工确认的留给用户自己决定
    selected.value = new Set(
      resp.plan.items.filter((i) => i.action !== "review").map((i) => i.index)
    );
  } catch (e) {
    err.value = errorText(e);
    scope.value = [];
  } finally {
    planning.value = false;
  }
}

async function applyPlan() {
  if (!plan.value || selectedCount.value === 0) return;

  // 直接删除没有回头路，多一道系统级确认。隔离区模式不需要——
  // 那边本来就能还原，多问一次只会让人对弹窗麻木。
  if (permanent.value) {
    const ok = await askConfirm(
      `将永久删除 ${thousands(selectedCount.value)} 项 / ${humanBytes(
        selectedBytes.value
      )}，删除后无法还原。\n\n只在对应的 agent 已经卸载、目录只剩残留时继续。`,
      { title: "确认永久删除", kind: "warning", okLabel: "永久删除", cancelLabel: "取消" }
    );
    if (!ok) return;
  }

  applying.value = true;
  err.value = "";
  try {
    result.value = await api.apply(planId.value, [...selected.value], permanent.value);
    plan.value = null;
    planId.value = "";
    selected.value = new Set();
    confirmed.value = false;
    scope.value = [];
    // 删完自动退回安全模式：不给"再顺手删一批"留机会
    if (permanent.value) permanent.value = false;
  } catch (e) {
    err.value = errorText(e);
  } finally {
    applying.value = false;
  }
}

function discardPlan() {
  plan.value = null;
  planId.value = "";
  selected.value = new Set();
  confirmed.value = false;
  scope.value = [];
}
</script>

<template>
  <div>
    <div class="page-head">
      <h2 class="page-title">清理</h2>
      <p class="page-desc">
        先生成计划，再逐条挑选。执行时只动你勾选的部分：默认移入隔离区、可随时还原；
        agent 已经卸载的残留可以直接删掉，立即释放空间。
      </p>
    </div>

    <ErrorPanel v-if="err" :error="err" :retry="makePlan" />

    <div class="card">
      <h3 class="card-title">筛选</h3>
      <div class="row">
        <label class="check">
          <input v-model="includeReview" type="checkbox" />
          连「需人工确认」项一起列出
        </label>
        <label class="check">
          <input v-model="includeRunning" type="checkbox" />
          允许清理正在运行的 agent
        </label>
        <span class="field">
          忽略小于
          <input v-model.number="minSizeMb" class="input" style="min-width: 70px" type="number" min="0" />
          MB 的单项
        </span>
      </div>

      <div class="chips">
        <span class="chips-label">处理范围</span>
        <label
          v-for="agent in agents"
          :key="agent.id"
          class="chip"
          :class="{ on: selectedAgents.includes(agent.id) }"
        >
          <input v-model="selectedAgents" type="checkbox" :value="agent.id" />
          {{ agent.name }}
        </label>
        <span v-if="!agents.length" class="faint">未检测到已安装的 agent</span>
        <span v-if="uncovered.length" class="faint">
          · {{ uncovered.join("、") }} 已安装但暂无规则，本次不处理
        </span>
        <button
          v-if="agents.length"
          class="chip ghost"
          @click="selectedAgents = agents.map((a) => a.id)"
        >
          全选
        </button>
      </div>
    </div>

    <div class="row" style="margin-bottom: 14px">
      <button
        class="btn primary"
        :disabled="planning || applying || nothingSelected"
        @click="makePlan"
      >
        <span v-if="planning" class="spinner" />
        {{ planning ? " 生成中…" : plan ? "重新生成计划" : "生成清理计划" }}
      </button>
      <span v-if="nothingSelected" class="faint">
        请在「处理范围」里至少选择一个 agent，或点「全选」
      </span>
      <span v-if="plan" class="muted">
        共 {{ thousands(plan.items.length) }} 项 / {{ humanBytes(planBytes) }}
      </span>
    </div>

    <div v-if="plan" class="card">
      <div class="row" style="justify-content: space-between; margin-bottom: 10px">
        <h3 class="card-title" style="margin: 0">计划明细</h3>
        <div class="row" style="gap: 6px">
          <button class="btn small" @click="selectAll">全选</button>
          <button class="btn small" @click="selectNone">全不选</button>
          <button class="btn small" @click="invertSelection">反选</button>
          <button class="btn small" @click="selectLowRisk">只选低风险</button>
        </div>
      </div>

      <div v-if="!plan.items.length" class="empty-block">
        <p class="empty-title">没有可清理的条目</p>

        <template v-if="scope.length">
          <p class="faint" style="margin: 0 0 10px">
            本次范围内一共 {{ thousands(scopeFiles) }} 个文件 /
            {{ humanBytes(scopeBytes) }}，按性质是这样分布的：
          </p>
          <table class="table" style="max-width: 560px; margin: 0 auto">
            <thead>
              <tr>
                <th>这些文件是什么</th>
                <th class="num">文件数</th>
                <th class="num">体积</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="s in scope" :key="s.class">
                <td>
                  <span class="tag" :class="s.class">{{ s.label }}</span>
                </td>
                <td class="num">{{ thousands(s.files) }}</td>
                <td class="num">{{ humanBytes(s.bytes) }}</td>
              </tr>
            </tbody>
          </table>
          <p class="faint" style="margin: 10px 0 0; line-height: 1.7">
            <template v-if="!scopeActionable.length">
              能清的是缓存、日志、可重建产物，而上面这些要么是程序本体 / 登录凭证（受保护），
              要么本来就是空目录 —— 所以一条都没有，<strong>不是扫描失败</strong>。
            </template>
            <template v-else>
              这里面确实有可清理 / 待确认的文件，但都被过滤掉了：看一下下方「已跳过」的原因，
              或者把「忽略小于」的阈值调回 0 再生成一次。
            </template>
            <template v-if="scopeUnknown.length">
              另有
              {{
                humanBytes(scopeUnknown.reduce((a, b) => a + b.bytes, 0))
              }}
              没有规则命中（默认保留）；想让它可判断，用
              <code>curator scan --dump-unmatched</code> 导出清单后补 rules/*.yaml。
            </template>
          </p>
        </template>
        <p v-else class="faint" style="margin: 0">
          这个范围里没有任何文件。
        </p>
      </div>

      <table v-else class="table">
        <thead>
          <tr>
            <th style="width: 34px"></th>
            <th>规则</th>
            <th>类别</th>
            <th>风险</th>
            <th class="num">最后写入</th>
            <th class="num">项数</th>
            <th class="num">体积</th>
          </tr>
        </thead>
        <tbody>
          <template v-for="group in groups" :key="group.key">
            <tr
              class="group-row"
              @click="expanded = expanded === group.key ? null : group.key"
            >
              <td>
                <input
                  type="checkbox"
                  :checked="groupState(group) === 'all'"
                  :indeterminate.prop="groupState(group) === 'part'"
                  @click.stop
                  @change="toggleGroup(group)"
                />
              </td>
              <td class="mono">
                {{ expanded === group.key ? "▾" : "▸" }} {{ group.key }}
              </td>
              <td>
                <span class="tag" :class="group.cls">{{ classLabel(group.cls) }}</span>
              </td>
              <td class="muted">{{ riskLabel(group.risk) }}</td>
              <td class="num muted" :title="exactDate(group.latest)">
                <span :class="{ stale: isStale(group.latest) }">{{ fmtAge(group.latest) }}</span>
              </td>
              <td class="num">{{ thousands(group.items.length) }}</td>
              <td class="num">{{ humanBytes(group.bytes) }}</td>
            </tr>

            <tr v-if="expanded === group.key">
              <td></td>
              <td colspan="6" style="padding: 0">
                <div class="items">
                  <div class="faint" style="padding: 6px 8px">
                    显示前 {{ Math.min(group.items.length, 100) }} 项，共
                    {{ thousands(group.items.length) }} 项
                  </div>
                  <label
                    v-for="item in group.items.slice(0, 100)"
                    :key="item.index"
                    class="item-row"
                  >
                    <input
                      type="checkbox"
                      :checked="selected.has(item.index)"
                      @change="toggleItem(item.index)"
                    />
                    <span class="path">{{ shortPath(item.path, 96) }}</span>
                    <span class="num muted">{{ humanBytes(item.bytes) }}</span>
                  </label>
                </div>
              </td>
            </tr>
          </template>
        </tbody>
      </table>

      <div v-if="plan.skipped.length" style="margin-top: 14px">
        <h3 class="card-title">
          已跳过 {{ thousands(plan.skipped.length) }} 项 /
          {{ humanBytes(plan.skipped.reduce((a, b) => a + b.bytes, 0)) }}
        </h3>
        <table class="table">
          <thead>
            <tr>
              <th>路径</th>
              <th>原因</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="(item, i) in plan.skipped.slice(0, 8)" :key="i">
              <td class="path">{{ shortPath(item.path, 60) }}</td>
              <td class="muted">{{ item.reason }}</td>
            </tr>
          </tbody>
        </table>
      </div>

      <div v-if="plan.items.length" class="footer">
        <div class="muted" style="margin-bottom: 10px">
          已勾选 <strong>{{ thousands(selectedCount) }}</strong> 项 /
          {{ humanBytes(selectedBytes) }}
        </div>

        <div class="modes">
          <label class="mode" :class="{ on: !permanent }">
            <input v-model="permanent" type="radio" :value="false" />
            <span>
              <strong>移入隔离区</strong>
              <em>还能还原，但空间要等隔离区清空才真的回来</em>
            </span>
          </label>
          <label class="mode danger" :class="{ on: permanent }">
            <input v-model="permanent" type="radio" :value="true" />
            <span>
              <strong>直接删除</strong>
              <em>立即释放空间，删了不能恢复</em>
            </span>
          </label>
        </div>

        <div v-if="permanent" class="banner danger" style="margin: 10px 0 0">
          直接删除不进隔离区，<strong>没有任何还原手段</strong>。仅用于对应 agent
          已经卸载、目录只剩残留的情况；还在用的 agent 请选「移入隔离区」。
          拿不准就看「最后写入」：一年没动过的目录，基本就是卸载后的残留。
        </div>

        <label class="check" style="margin-top: 10px">
          <input v-model="confirmed" type="checkbox" />
          <template v-if="permanent">
            我确认这些 agent 已卸载，勾选的 {{ thousands(selectedCount) }} 项会被永久删除
          </template>
          <template v-else>
            确认把勾选的 {{ thousands(selectedCount) }} 项移入隔离区
          </template>
        </label>
        <div class="row" style="margin-top: 10px">
          <button
            class="btn danger"
            :disabled="!confirmed || applying || selectedCount === 0"
            @click="applyPlan"
          >
            <span v-if="applying" class="spinner" />
            {{ applying ? " 执行中…" : permanent ? "永久删除" : "执行清理" }}
          </button>
          <button class="btn" :disabled="applying" @click="discardPlan">取消</button>
        </div>
      </div>
    </div>

    <div v-if="result" class="card">
      <h3 class="card-title">
        {{ result.permanent ? "已永久删除（不可还原）" : "已移入隔离区" }}
      </h3>
      <div class="result">
        批次号 {{ result.runId }}
        {{ result.permanent ? "删除" : "移动" }}
        {{ thousands(result.moved) }} 项 / {{ humanBytes(result.bytes) }}
        <template v-if="result.permanent && result.prunedDirs">
          顺带回收空目录 {{ thousands(result.prunedDirs) }} 个
        </template>
        {{ result.permanent ? "审计记录" : "位置" }} {{ result.runDir }}
        <template v-if="result.failures.length">
          {{ result.failures.length }} 项跳过（未删除）
        </template>
      </div>
      <div class="row" style="margin-top: 12px">
        <button
          v-if="!result.permanent"
          class="btn primary"
          @click="emit('navigate', 'vault')"
        >
          去隔离区看看
        </button>
        <button class="btn" @click="result = null">继续清理</button>
        <span class="faint">
          {{
            result.permanent
              ? "文件已不在磁盘上，审计记录只留路径与体积"
              : "还原不会覆盖已有文件"
          }}
        </span>
      </div>
    </div>
  </div>
</template>

<style scoped>
.group-row {
  cursor: pointer;
}

.group-row:hover {
  background: #fafaf7;
}

.items {
  background: #fcfcfa;
  border-top: 1px solid var(--border);
  border-bottom: 1px solid var(--border);
  max-height: 340px;
  overflow-y: auto;
}

.item-row {
  display: grid;
  grid-template-columns: 24px 1fr auto;
  gap: 10px;
  align-items: center;
  padding: 3px 10px 3px 18px;
  cursor: pointer;
}

.item-row:hover {
  background: #f4f4ef;
}

.footer {
  margin-top: 16px;
  padding-top: 14px;
  border-top: 1px solid var(--border);
}

/* 空态不再是"一句没有"，而是一张能解释清楚的分布表 */
.empty-block {
  padding: 10px 0 4px;
}

.empty-title {
  margin: 0 0 10px;
  text-align: center;
  font-weight: 500;
  color: var(--muted);
}

.empty-block code {
  font-family: var(--mono);
  font-size: 11.5px;
  background: #f4f4ef;
  padding: 1px 4px;
  border-radius: 4px;
}

/* 两种处置方式并排：一眼看出区别是"能不能还原"，而不是"按钮颜色不同" */
.modes {
  display: grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  gap: 10px;
}

.mode {
  display: flex;
  align-items: flex-start;
  gap: 8px;
  padding: 9px 12px;
  border: 1px solid var(--border-strong);
  border-radius: 10px;
  background: #fff;
  cursor: pointer;
}

.mode input {
  margin: 2px 0 0;
}

.mode strong {
  display: block;
  font-size: 12.5px;
  font-weight: 600;
}

.mode em {
  font-style: normal;
  font-size: 11.5px;
  color: var(--muted);
  line-height: 1.5;
}

.mode.on {
  border-color: var(--accent);
  background: var(--accent-soft);
}

.mode.on strong {
  color: var(--accent);
}

.mode.danger.on {
  border-color: var(--danger);
  background: var(--danger-soft);
}

.mode.danger.on strong {
  color: var(--danger);
}

/* 一年没写入过的目录：提示"这大概是残留"，但不替用户下结论 */
.stale {
  color: var(--warn);
  font-weight: 600;
}
</style>
