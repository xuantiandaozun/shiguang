// 内置插件引用的 React 组件（plugin.json 里的 "component": "builtin:名字"）。
// 只有内置插件可以用 component；用户插件用 entry（iframe 页面）或 view（声明式 JSON）。
import React from "react";
import FloatBall from "../windows/FloatBall";
import ChatPanel from "../windows/ChatPanel";
import MainWindow from "../windows/MainWindow";
import AppletWindow from "../windows/AppletWindow";
import Reminder from "../windows/Reminder";
import DelegationWindow from "../windows/DelegationWindow";
import AgentRunWindow from "../windows/AgentRunWindow";
import ReplyReader from "../windows/ReplyReader";
import CaptureOverlay from "../windows/CaptureOverlay";
import TodosTab from "../components/TodosTab";
import TasksTab from "../components/TasksTab";
import ServersTab from "../components/ServersTab";
import DatabasesTab from "../components/DatabasesTab";
import DelegationsTab from "../components/DelegationsTab";
import WorkspacesTab from "../components/WorkspacesTab";
import RecorderTab from "../components/RecorderTab";
import RecorderEditor from "../components/RecorderEditor";
import SkillsTab from "../components/SkillsTab";
import UsageTab from "../components/UsageTab";
import SettingsTab from "../components/SettingsTab";
import CloudTab from "../components/CloudTab";
import DeviceManagementTab from "../components/DeviceManagementTab";
import PluginsTab from "./PluginsTab";

const ServerTerminal = React.lazy(() => import("../windows/ServerTerminal"));
const ServerSftp = React.lazy(() => import("../windows/ServerSftp"));
const DeviceWindow = React.lazy(() => import("../windows/DeviceWindow"));

// 用函数延迟建表：MainWindow 等组件又会引用插件挂载模块，避免循环导入时取到未初始化的绑定。
const table = (): Record<string, React.ComponentType> => ({
  FloatBall,
  ChatPanel,
  MainWindow,
  AppletWindow,
  Reminder,
  DelegationWindow,
  AgentRunWindow,
  ReplyReader,
  CaptureOverlay,
  ServerTerminal,
  ServerSftp,
  DeviceWindow,
  TodosTab,
  TasksTab,
  ServersTab,
  DatabasesTab,
  DelegationsTab,
  WorkspacesTab,
  RecorderTab,
  RecorderEditor,
  SkillsTab,
  UsageTab,
  SettingsTab,
  CloudTab,
  DeviceManagementTab,
  PluginsTab,
});
let cached: Record<string, React.ComponentType> | null = null;

export function builtinComponent(ref?: string): React.ComponentType | null {
  if (!ref?.startsWith("builtin:")) return null;
  cached ??= table();
  return cached[ref.slice("builtin:".length)] ?? null;
}

/** 内置窗口路由。插件清单加载前也能立即渲染，避免启动闪屏。 */
export const BUILTIN_WINDOWS: Record<string, string> = {
  floatball: "builtin:FloatBall",
  chat: "builtin:ChatPanel",
  main: "builtin:MainWindow",
  applet: "builtin:AppletWindow",
  terminal: "builtin:ServerTerminal",
  sftp: "builtin:ServerSftp",
  device: "builtin:DeviceWindow",
  reminder: "builtin:Reminder",
  delegation: "builtin:DelegationWindow",
  "agent-run": "builtin:AgentRunWindow",
  "reply-reader": "builtin:ReplyReader",
  capture: "builtin:CaptureOverlay",
};
