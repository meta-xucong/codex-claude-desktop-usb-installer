import { act, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { listen } from "@tauri-apps/api/event";

import { managerApi, type UpdateInfo } from "../../services/managerApi";
import type { OfflinePayloadReport, OfflineStageReport, UsbGuardStatus } from "../../shared/types";
import { I18nProvider } from "../i18n";
import { ThemeProvider } from "../theme";
import { OfflineHome } from "./OfflineHome";

vi.mock("../../services/managerApi", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../services/managerApi")>();
  return {
    ...actual,
    managerApi: {
      offlinePayloadProbe: vi.fn(),
      winCheckInstallPreflight: vi.fn(),
      offlinePayloadStage: vi.fn(),
      offlinePayloadCleanup: vi.fn(),
      winStatus: vi.fn(),
      winAdopt: vi.fn(),
      winInstallHistoricalRelease: vi.fn(),
      winLaunch: vi.fn(),
      usbClaudeStatus: vi.fn(),
      usbManagerCheck: vi.fn().mockResolvedValue({kind:"current",current:2026121402}),
      usbManagerApply: vi.fn().mockResolvedValue(false),
      usbManagerCancel: vi.fn(),
      usbClaudeCheckUpdate: vi.fn().mockResolvedValue({kind:"none"}),
      usbClaudeUpdate: vi.fn(),
      usbClaudePrepare: vi.fn(),
      usbClaudeOpen: vi.fn(),
      usbHostStatus: vi.fn(),
      initializeUsbHost: vi.fn(),
      getOperationSnapshot: vi.fn(),
      checkCodexPayloadUpdate: vi.fn(),
      applyCodexPayloadUpdate: vi.fn(),
      installAndLaunchCcswitch: vi.fn(),
      gatewayModelProbe: vi.fn(),
      cancelGatewayModelProbe: vi.fn(),
      manageNativeModelCatalog: vi.fn(),
      manageClaudeModels: vi.fn(),
      accountStatus: vi.fn(),
      accountLogin: vi.fn(),
      accountRefresh: vi.fn(),
      accountRedeem: vi.fn(),
      capabilityPackStatus: vi.fn(),
      mediaModelCatalog: vi.fn(),
      mediaModelSettings: vi.fn(),
      installCapabilityPack: vi.fn(),
      usbGuardStatus: vi.fn(),
      openLogsDir: vi.fn(),
    },
  };
});

const api = vi.mocked(managerApi);
const listenMock = vi.mocked(listen);

const PAYLOAD: OfflinePayloadReport = {
  ready: true,
  manifestPath: "F:\\manifest.json",
  payloadPath: "F:\\payload\\OpenAI.Codex_x64.msix",
  fileName: "OpenAI.Codex_x64.msix",
  size: 1024,
  sha256: "a".repeat(64),
  hashVerified: true,
  packageName: "OpenAI.Codex",
  packageVersion: "26.602.3474.0",
  codexDesktopVersion: "26.602.40724",
  architecture: "x64",
  minWindowsBuild: "19041",
  appEntry: "app\\Codex.exe",
  appVersionVerified: true,
  releaseTag: "local-signed-26.602.40724",
  authenticode: {
    trusted: true,
    publisherIsOpenai: true,
    status: "Valid",
    statusMessage: "ok",
    subject: "CN=OpenAI",
    issuer: "Microsoft Marketplace CA",
    thumbprint: "ABC",
  },
  warning: null,
};

const STAGE: OfflineStageReport = {
  sourcePath: PAYLOAD.payloadPath,
  stagedPath: "C:\\Users\\test\\AppData\\Local\\Temp\\CodexDesktopInstaller\\OpenAI.Codex_x64.msix",
  size: PAYLOAD.size,
  sha256: PAYLOAD.sha256,
  payload: PAYLOAD,
};

const USB_GUARD: UsbGuardStatus = {
  schemaVersion: 1,
  status: "authorized",
  watchdog: "running",
  removable: true,
  driveRoot: "F:\\",
  bundlePath: "F:\\usb-oneclick",
  bundleRelativePath: "usb-oneclick",
  signed: true,
  codexAllowed: true,
  lastCheckedAtMs: Date.now(),
  missingSinceMs: null,
  countdownSeconds: null,
  managedProcesses: [],
  message: "U 盘已验证，签名许可证有效",
};

const USB_PORTABLE_CODEX = {
  path: "F:\\usb-oneclick\\apps\\Codex",
  version: PAYLOAD.codexDesktopVersion,
  arch: "x64",
  source: "portable",
  packageFamilyName: null,
  packageVolume: null,
};

function renderView(onOpenUninstall = vi.fn(), feishuConnectionRequest = 0) {
  return render(
    <ThemeProvider>
      <I18nProvider>
        <OfflineHome onOpenSettings={vi.fn()} onOpenUninstall={onOpenUninstall} feishuConnectionRequest={feishuConnectionRequest} />
      </I18nProvider>
    </ThemeProvider>,
  );
}

describe("OfflineHome", () => {
  it("leaves the single-client edition free of Claude probes", async () => {
    renderView();
    await screen.findByText("安装包已准备好");
    expect(api.offlinePayloadProbe).toHaveBeenCalledWith(undefined, true);
    expect(api.usbClaudeStatus).not.toHaveBeenCalled();
    expect(screen.queryByRole("button", { name: /Claude/ })).not.toBeInTheDocument();
  });

  const installedDual = { status: "managed", installed: USB_PORTABLE_CODEX,
    usbPayloadVersion: PAYLOAD.codexDesktopVersion, usbClaudeIncluded: true } as const;

  it.each(["install", "prepare"] as const)("offers installation without a Claude launch for a disconnected host (%s)", async (state) => {
    api.winStatus.mockResolvedValue({ status: "none", installed: null, usbClaudeIncluded: true });
    api.usbClaudeStatus.mockResolvedValue(state);
    renderView();
    expect(await screen.findByRole("button", { name: "一键安装 Codex 和 Claude" })).toBeEnabled();
    await waitFor(() => expect(api.usbClaudeStatus).toHaveBeenCalled());
    expect(screen.queryByRole("button", { name: "启动 Claude" })).not.toBeInTheDocument();
    expect(api.usbClaudePrepare).not.toHaveBeenCalled();
  });

  it("checks the USB manager only on demand and stages only the selected manager", async () => {
    api.winStatus.mockResolvedValue(installedDual);
    api.usbManagerCheck.mockResolvedValueOnce({kind:"available",token:"mgr-3",current:2026121402,latest:2026121403,size:30522880});
    api.checkCodexPayloadUpdate.mockResolvedValue({kind:"none"});
    renderView();
    const check = await screen.findByTestId("codex-payload-update");
    expect(api.usbManagerCheck).not.toHaveBeenCalled();
    await userEvent.click(check);
    await userEvent.click(await screen.findByRole("button",{name:"更新管理器"}));
    expect(await screen.findByText(/退出两端后/)).toBeVisible();
    expect(api.usbManagerApply).toHaveBeenCalledWith("mgr-3", false);
    expect(api.usbClaudeUpdate).not.toHaveBeenCalled();
    expect(api.applyCodexPayloadUpdate).not.toHaveBeenCalled();
  });

  it("does not block desktop update results when the manager feed fails", async () => {
    api.winStatus.mockResolvedValue(installedDual);
    api.usbManagerCheck.mockRejectedValueOnce(new Error("manager-feed-offline"));
    api.usbClaudeCheckUpdate.mockResolvedValueOnce({kind:"available",currentVersion:"6.1",latestVersion:"6.2",codeVersion:"2.5",expected:"6.2/2.5"});
    renderView();
    await userEvent.click(await screen.findByTestId("codex-payload-update"));
    expect(await screen.findByText("manager-feed-offline")).toBeVisible();
    expect(await screen.findByRole("button",{name:"更新 Claude"})).toBeEnabled();
    await userEvent.click(within(screen.getByRole("dialog")).getByRole("button",{name:"重试"}));
    await waitFor(() => expect(api.usbManagerCheck).toHaveBeenCalledTimes(2));
    expect(api.usbClaudeCheckUpdate).toHaveBeenCalledTimes(1);
  });

  it("keeps Claude transfer progress, failure detail and retry in the update sheet", async () => {
    let emit!: (event: {payload: string}) => void;
    vi.mocked(listen).mockImplementation(async (event, callback) => {
      if (event === "claude-desktop://progress") emit = callback as typeof emit;
      return () => {};
    });
    api.winStatus.mockResolvedValue(installedDual);
    api.checkCodexPayloadUpdate.mockResolvedValue({kind:"none"});
    api.usbClaudeCheckUpdate.mockResolvedValue({kind:"available", currentVersion:"6.1", latestVersion:"6.2", codeVersion:"2.5", expected:"6.2/2.5"});
    let fail!: (cause: unknown) => void;
    api.usbClaudeUpdate.mockImplementationOnce(() => new Promise((_resolve, reject) => {fail = reject;})).mockResolvedValueOnce(true);
    renderView();
    await userEvent.click(await screen.findByTestId("codex-payload-update"));
    await userEvent.click(await screen.findByRole("button", {name:"更新 Claude"}));
    act(() => emit({payload:"update:desktop 37"}));
    expect(await screen.findByText(/正在下载 Claude 桌面安装包.*37%/)).toBeVisible();
    await act(async () => fail({code:"claude_deployment", message:"下载 Claude 桌面安装包失败（HTTP 503）。"}));
    const sheet = screen.getByRole("dialog");
    expect(within(sheet).getByText(/HTTP 503/)).toBeVisible();
    await userEvent.click(within(sheet).getByRole("button",{name:"重试"}));
    expect(api.usbClaudeUpdate.mock.calls).toEqual([["6.2/2.5"],["6.2/2.5"]]);
    expect(within(sheet).queryByText(/HTTP 503/)).toBeNull();
    expect(api.applyCodexPayloadUpdate).not.toHaveBeenCalled();
  });

  it.each(["none", "unavailable"] as const)("checks each app independently when Codex is %s", async kind => {
    api.winStatus.mockResolvedValue(installedDual);
    api.checkCodexPayloadUpdate.mockResolvedValue(kind === "none" ? {kind} : {kind, message:"Codex source unavailable"});
    api.usbClaudeCheckUpdate.mockResolvedValue({kind:"available", currentVersion:"6.1", latestVersion:"6.2", codeVersion:"2.5", expected:"6.2/2.5"});
    renderView();
    await userEvent.click(await screen.findByTestId("codex-payload-update"));
    const action = await screen.findByRole("button",{name:"更新 Claude"});
    expect(screen.queryByRole("button",{name:"更新 Codex"})).toBeNull();
    expect(api.usbClaudeUpdate).not.toHaveBeenCalled();
    expect(api.usbClaudePrepare).not.toHaveBeenCalled();
    await userEvent.click(action);
    await waitFor(() => expect(api.usbClaudeUpdate).toHaveBeenCalledWith("6.2/2.5"));
    expect(api.applyCodexPayloadUpdate).not.toHaveBeenCalled();
  });

  it("lets Claude update while the Codex check is still pending, then offers Codex separately", async () => {
    api.winStatus.mockResolvedValue(installedDual);
    let resolveCodex!: (value: Awaited<ReturnType<typeof managerApi.checkCodexPayloadUpdate>>) => void;
    api.checkCodexPayloadUpdate.mockImplementationOnce(() => new Promise(resolve => { resolveCodex = resolve; }));
    api.usbClaudeCheckUpdate.mockResolvedValue({kind:"available", currentVersion:"6.1", latestVersion:"6.2", codeVersion:"2.5", expected:"6.2/2.5", targetHasGeminiPicker:false});
    renderView();
    await userEvent.click(await screen.findByTestId("codex-payload-update"));
    await userEvent.click(await screen.findByRole("button",{name:"更新 Claude"}));
    await waitFor(() => expect(api.usbClaudeUpdate).toHaveBeenCalledTimes(1));
    await act(async () => resolveCodex({kind:"available",info:{channel:"codex",currentVersion:"1",latestVersion:"2",payload:{},requiresRestart:false,releaseNotes:null,sizeBytes:null}}));
    expect(await screen.findByRole("button",{name:"更新 Codex"})).toBeVisible();
    expect(await screen.findByRole("button",{name:"切换到随包第三方模型兼容版 6.28899.6"})).toBeEnabled();
    expect(api.applyCodexPayloadUpdate).not.toHaveBeenCalled();
  });

  it("reports two current apps without an update operation", async () => {
    api.winStatus.mockResolvedValue(installedDual);
    api.checkCodexPayloadUpdate.mockResolvedValue({kind:"none"});
    api.usbClaudeCheckUpdate.mockResolvedValue({kind:"none"});
    renderView();
    await userEvent.click(await screen.findByTestId("codex-payload-update"));
    expect(await screen.findByText("Claude 暂无可用更新。")).toBeVisible();
    expect(screen.queryByRole("button",{name:/^更新 (Codex|Claude)$/})).toBeNull();
    expect(api.usbClaudeUpdate).not.toHaveBeenCalled();
  });

  it("shows the relay pair and keeps the working Gemini version selectable for launch", async () => {
    api.winStatus.mockResolvedValue(installedDual);
    api.usbClaudeStatus.mockResolvedValue("ready");
    api.usbClaudeCheckUpdate.mockResolvedValue({kind:"pinned", currentVersion:"1.4758.0.0", latestVersion:"6.28899.6.0", codeVersion:"2.1.330"});
    renderView();
    await userEvent.click(await screen.findByTestId("codex-payload-update"));
    expect(await screen.findByText(/Gemini 兼容版 1\.4758\.0\.0.*6\.28899\.6\.0.*2\.1\.330/)).toBeVisible();
    expect(screen.queryByRole("button", {name:"更新 Claude"})).toBeNull();
    expect(api.usbClaudeUpdate).not.toHaveBeenCalled();
    await userEvent.click(within(screen.getByRole("dialog")).getByRole("button", {name:"关闭"}));
    expect(await screen.findByRole("button", {name:"启动 Claude"})).toBeEnabled();
  });

  it("resumes a pending Claude update from the sheet and shows the resulting offer", async () => {
    api.winStatus.mockResolvedValue(installedDual);
    api.usbClaudeCheckUpdate.mockResolvedValueOnce({kind:"recover"}).mockResolvedValueOnce({kind:"none"});
    api.usbClaudeUpdate.mockResolvedValue(true);
    renderView();
    await userEvent.click(await screen.findByTestId("codex-payload-update"));
    await userEvent.click(await screen.findByRole("button", {name:"继续恢复 Claude 更新"}));
    await waitFor(() => expect(api.usbClaudeCheckUpdate).toHaveBeenCalledTimes(2));
    expect(api.usbClaudeUpdate).toHaveBeenCalledWith("recover");
    expect(api.applyCodexPayloadUpdate).not.toHaveBeenCalled();
  });

  it("can select the local Gemini desktop explicitly when the update source is offline", async () => {
    api.winStatus.mockResolvedValue(installedDual);
    api.usbClaudeCheckUpdate.mockResolvedValueOnce({kind:"sourceUnavailable", canSelectBundledGemini:true})
      .mockResolvedValueOnce({kind:"sourceUnavailable", canSelectBundledGemini:false});
    api.usbClaudePrepare.mockResolvedValue();
    renderView();
    await userEvent.click(await screen.findByTestId("codex-payload-update"));
    const label = "切换到随包第三方模型兼容版 6.28899.6";
    const action = await screen.findByRole("button", {name:label});
    expect(api.usbClaudePrepare).not.toHaveBeenCalled();
    await userEvent.click(action);
    await waitFor(() => expect(screen.queryByRole("button", {name:label})).toBeNull());
    expect(api.usbClaudePrepare).toHaveBeenCalledWith(true);
    expect(api.usbClaudeUpdate).not.toHaveBeenCalled();
    expect(api.applyCodexPayloadUpdate).not.toHaveBeenCalled();
  });

  it("installs both clients once after the Codex account handoff", async () => {
    api.winStatus.mockResolvedValue({ status: "none", installed: null, usbClaudeIncluded: true });
    api.winInstallHistoricalRelease.mockImplementationOnce(async () => {
      api.winStatus.mockResolvedValue(installedDual);
      return { success: true, message: "installed" } as never;
    });
    renderView();
    await userEvent.click(await screen.findByRole("button", { name: "一键安装 Codex 和 Claude" }));
    await waitFor(() => expect(api.usbClaudePrepare).toHaveBeenCalledTimes(1));
    expect(api.installAndLaunchCcswitch.mock.invocationCallOrder[0]).toBeLessThan(api.usbClaudePrepare.mock.invocationCallOrder[0]);
    expect(await screen.findByRole("button", { name: "启动 Claude" })).toBeEnabled();
    expect(screen.getByRole("button", { name: "启动 Codex" })).toBeEnabled();
    expect(api.usbClaudeOpen).not.toHaveBeenCalled();
    expect(api.winLaunch).not.toHaveBeenCalled();
  });

  it("prepares Claude after account handoff even if media registration failed", async () => {
    const pending = { required: true, ready: false, accountReady: true, capabilitiesReady: false,
      conflict: false, message: "核心能力尚未准备完成" };
    api.usbHostStatus.mockResolvedValue(pending);
    api.usbClaudeStatus.mockResolvedValue("prepare");
    api.usbClaudePrepare.mockImplementationOnce(async () => { api.usbClaudeStatus.mockResolvedValue("components-pending"); });
    api.winStatus.mockResolvedValue({ status: "none", installed: null, usbClaudeIncluded: true });
    api.winInstallHistoricalRelease.mockImplementationOnce(async () => {
      api.winStatus.mockResolvedValue(installedDual);
      return { success: true, message: "installed" } as never;
    });
    api.installCapabilityPack.mockRejectedValueOnce(new Error("fixture capability failure"));
    renderView();
    await userEvent.click(await screen.findByRole("button", { name: "一键安装 Codex 和 Claude" }));
    const hint = await screen.findByText(/部分工具或技能待修复/);
    expect(await screen.findByRole("button", { name: "启动 Claude" })).toBeEnabled();
    expect(screen.getByRole("button", { name: "启动 Codex" })).toBeEnabled();
    expect(api.usbClaudePrepare).toHaveBeenCalledTimes(1);
    expect(api.installAndLaunchCcswitch.mock.invocationCallOrder[0]).toBeLessThan(api.usbClaudePrepare.mock.invocationCallOrder[0]);
    await userEvent.click(within(hint).getByRole("button", { name: "组件修复" }));
    expect(await screen.findByRole("button", { name: "安装 / 修复能力包" })).toBeEnabled();
    expect(api.initializeUsbHost).not.toHaveBeenCalled();
    expect(api.winInstallHistoricalRelease).toHaveBeenCalledTimes(1);
    expect(api.usbClaudeOpen).not.toHaveBeenCalled();
  });

  it("offers Claude configuration on reopening a PC with incomplete components", async () => {
    api.winStatus.mockResolvedValue(installedDual);
    api.usbHostStatus.mockResolvedValue({ required: true, ready: false, accountReady: true,
      capabilitiesReady: false, conflict: false, message: "components" });
    api.usbClaudeStatus.mockResolvedValue("prepare");
    api.usbClaudePrepare.mockImplementationOnce(async () => { api.usbClaudeStatus.mockResolvedValue("components-pending"); });
    renderView();
    await userEvent.click(await screen.findByRole("button", { name: "完成 Claude 配置" }));
    expect(await screen.findByRole("button", { name: "启动 Claude" })).toBeEnabled();
    expect(api.usbHostStatus).toHaveBeenCalledWith({ overview: true });
    expect(api.usbClaudePrepare).toHaveBeenCalledTimes(1);
    expect(api.winInstallHistoricalRelease).not.toHaveBeenCalled();
    expect(api.initializeUsbHost).not.toHaveBeenCalled();
  });

  it("prepares both clients without reinstalling the USB program on a new computer", async () => {
    api.winStatus.mockResolvedValue(installedDual);
    api.usbHostStatus.mockResolvedValue({ required: true, ready: false, accountReady: false,
      capabilitiesReady: false, conflict: false, message: "本机待初始化" });
    api.initializeUsbHost.mockResolvedValue({ required: true, ready: false, accountReady: true,
      capabilitiesReady: false, conflict: false, message: "components pending" });
    renderView();
    await userEvent.click(await screen.findByRole("button", { name: "在本机配置 Codex 和 Claude" }));
    await waitFor(() => expect(api.usbClaudePrepare).toHaveBeenCalledTimes(1));
    expect(api.initializeUsbHost).toHaveBeenCalledWith(true);
    expect(api.winInstallHistoricalRelease).not.toHaveBeenCalled();
    expect(api.usbClaudeOpen).not.toHaveBeenCalled();
    expect(api.winLaunch).not.toHaveBeenCalled();
  });

  it("opens both installed desktops with failed components and clears the warning after repair", async () => {
    const pending = { required: true, ready: false, accountReady: true, capabilitiesReady: false, conflict: false, message: "components" };
    api.winStatus.mockResolvedValue(installedDual);
    api.usbHostStatus.mockResolvedValue(pending);
    api.usbClaudeStatus.mockResolvedValue("components-pending");
    renderView();
    await userEvent.click(await screen.findByRole("button", { name: "启动 Claude" }));
    await userEvent.click(await screen.findByRole("button", { name: "启动 Codex" }));
    expect(api.winLaunch).toHaveBeenCalledTimes(1);
    expect(api.usbClaudeOpen).toHaveBeenCalledTimes(1);
    const hint = await screen.findByText(/部分工具或技能待修复/);
    await userEvent.click(within(hint).getByRole("button", { name: "组件修复" }));
    const apply = await screen.findByRole("button", { name: "安装 / 修复能力包" });
    const previous = api.installCapabilityPack.getMockImplementation()!;
    api.installCapabilityPack.mockImplementationOnce(async (...args) => {
      const result = await previous(...args);
      api.usbHostStatus.mockResolvedValue({ ...pending, ready: true, capabilitiesReady: true });
      api.usbClaudeStatus.mockResolvedValue("ready");
      return result;
    });
    await userEvent.click(apply);
    await waitFor(() => expect(api.installCapabilityPack).toHaveBeenCalledTimes(1));
    await userEvent.click(within(screen.getByRole("dialog")).getByRole("button", { name: "关闭" }));
    await waitFor(() => expect(screen.queryByText(/部分工具或技能待修复/)).toBeNull());
    expect(screen.getByRole("button", { name: "启动 Codex" })).toBeEnabled();
    expect(await screen.findByRole("button", { name: "启动 Claude" })).toBeEnabled();
    expect(api.usbClaudePrepare).not.toHaveBeenCalled();
    expect(api.initializeUsbHost).not.toHaveBeenCalled();
  });

  it("launches only the selected client", async () => {
    api.winStatus.mockResolvedValue(installedDual);
    renderView();
    await userEvent.click(await screen.findByRole("button", { name: "启动 Claude" }));
    expect(api.usbClaudeOpen).toHaveBeenCalledTimes(1);
    expect(api.winLaunch).not.toHaveBeenCalled();
    await userEvent.click(screen.getByRole("button", { name: "启动 Codex" }));
    expect(api.winLaunch).toHaveBeenCalledTimes(1);
    expect(api.usbClaudeOpen).toHaveBeenCalledTimes(1);
    expect(api.usbClaudePrepare).not.toHaveBeenCalled();
    expect(api.manageClaudeModels).not.toHaveBeenCalled();
    expect(api.manageNativeModelCatalog).not.toHaveBeenCalled();
    expect(api.gatewayModelProbe).not.toHaveBeenCalled();
    expect(api.mediaModelCatalog).not.toHaveBeenCalled();
  });

  it("keeps the installed program available when initializing a new PC fails", async () => {
    api.winStatus.mockResolvedValue(installedDual);
    const pending = { required: true, ready: false, accountReady: false,
      capabilitiesReady: true, conflict: false, message: "U 盘账号尚未就绪" };
    api.usbHostStatus.mockResolvedValue(pending);
    api.initializeUsbHost.mockResolvedValue(pending);
    renderView();
    await userEvent.click(await screen.findByRole("button", { name: "在本机配置 Codex 和 Claude" }));
    await waitFor(() => expect(api.initializeUsbHost).toHaveBeenCalledTimes(1));
    expect(await screen.findByRole("button", { name: "在本机配置 Codex 和 Claude" })).toBeEnabled();
    expect(api.usbClaudePrepare).not.toHaveBeenCalled();
    expect(api.winInstallHistoricalRelease).not.toHaveBeenCalled();
  });

  it("keeps Codex available and retries only the failed Claude setup", async () => {
    api.winStatus.mockResolvedValue(installedDual);
    api.usbClaudeStatus.mockResolvedValue("prepare");
    api.usbClaudePrepare.mockRejectedValueOnce(new Error("fixture")).mockImplementationOnce(async () => {
      api.usbClaudeStatus.mockResolvedValue("ready");
    });
    renderView();
    await userEvent.click(await screen.findByRole("button", { name: "完成 Claude 配置" }));
    await userEvent.click(await screen.findByRole("button", { name: "重试 Claude" }));
    expect(screen.getByRole("button", { name: "启动 Codex" })).toBeEnabled();
    expect(await screen.findByRole("button", { name: "启动 Claude" })).toBeEnabled();
    expect(api.usbClaudePrepare).toHaveBeenCalledTimes(2);
    expect(api.winInstallHistoricalRelease).not.toHaveBeenCalled();
    expect(api.usbClaudeOpen).not.toHaveBeenCalled();
  });

  it("keeps the Claude launch action after an activation error if setup is ready", async () => {
    api.winStatus.mockResolvedValue(installedDual);
    api.usbClaudeOpen.mockRejectedValueOnce(new Error("window unavailable"));
    renderView();
    const launch = await screen.findByRole("button", { name: "启动 Claude" });
    expect(launch).toHaveClass("claude-launch");
    await userEvent.click(launch);
    await waitFor(() => expect(screen.getByRole("button", { name: "启动 Claude" })).toBeEnabled());
    await userEvent.click(screen.getByRole("button", { name: "启动 Claude" }));
    expect(api.usbClaudeOpen).toHaveBeenCalledTimes(2);
    expect(api.usbClaudePrepare).not.toHaveBeenCalled();
  });

  it("shows the current Claude install stage when reattaching without starting another setup", async () => {
    api.winStatus.mockResolvedValue(installedDual);
    api.getOperationSnapshot.mockResolvedValue({ id: "setup", kind: "install", phase: "finishing",
      progress: { source: "claude-desktop:connections", downloaded: 0, total: 0 }, paused: false,
      cancellable: false, interruptible: false } as never);
    renderView();
    const bar = await screen.findByTestId("install-progress-bar");
    expect(bar).toHaveAttribute("aria-valuenow", "60");
    expect(bar.querySelectorAll('[data-state="complete"]')).toHaveLength(3);
    expect(screen.getByText("正在同步 Claude 工具连接")).toBeVisible();
    expect(api.usbClaudePrepare).not.toHaveBeenCalled();
  });

  it("resets the active segment at the Claude runtime handoff and fills it only on completion", async () => {
    let emit: ((event: { payload: string }) => void) | undefined;
    listenMock.mockImplementation((event: string, callback: unknown) => {
      if (event === "claude-desktop://progress") emit = callback as typeof emit;
      return Promise.resolve(() => {});
    });
    api.winStatus.mockResolvedValue(installedDual);
    api.getOperationSnapshot.mockResolvedValue({ id: "setup", kind: "install", phase: "finishing",
      progress: { source: "claude-desktop:profile", downloaded: 0, total: 0 }, paused: false,
      cancellable: false, interruptible: false } as never);
    renderView();
    const bar = await screen.findByTestId("install-progress-bar");
    expect(bar).toHaveAttribute("aria-valuenow", "66");
    for (const [stage, percent] of [["runtime", 0], ["skills", 40], ["connections", 60], ["finalize", 80], ["complete", 100]] as const) {
      emit!({ payload: stage });
      await waitFor(() => expect(bar).toHaveAttribute("aria-valuenow", String(percent)));
      expect(bar.querySelectorAll('[data-state="complete"]')).toHaveLength(3);
      expect(bar.querySelector('[data-state="active"] .install-stage-fill')).toHaveStyle({ width: `${percent}%` });
    }
  });

  it("does not prepare an unauthorized dual-client drive", async () => {
    api.winStatus.mockResolvedValue({ installed: null, status: "none", usbClaudeIncluded: true });
    api.usbGuardStatus.mockResolvedValue({ ...USB_GUARD, signed: false, codexAllowed: false });
    renderView();
    await waitFor(() => expect(api.usbGuardStatus).toHaveBeenCalled());
    expect(api.usbClaudeStatus).not.toHaveBeenCalled();
    expect(api.usbClaudePrepare).not.toHaveBeenCalled();
  });

  it("observes an ongoing setup without starting another after reload", async () => {
    api.winStatus.mockResolvedValue(installedDual);
    api.getOperationSnapshot.mockResolvedValueOnce({ id: "claude-test", kind: "install", phase: "finishing",
      progress: { source: "claude-desktop", downloaded: 0, total: 0, phase: "finishing" },
      paused: false, cancellable: false, interruptible: false }).mockResolvedValue(null);
    renderView();
    expect(await screen.findByRole("button", { name: "正在准备 Claude…" })).toBeDisabled();
    expect(await screen.findByRole("button", { name: "启动 Claude" }, { timeout: 4000 })).toBeEnabled();
    expect(api.usbClaudePrepare).not.toHaveBeenCalled();
  });
  beforeEach(() => {
    vi.resetAllMocks();
    api.usbManagerCheck.mockResolvedValue({kind:"current",current:2026121402});
    api.usbManagerApply.mockResolvedValue(false);
    api.usbClaudeCheckUpdate.mockResolvedValue({kind:'none'});
    api.usbClaudeStatus.mockResolvedValue("ready");
    api.usbClaudePrepare.mockResolvedValue();
    localStorage.removeItem("codex-usb-ccswitch-injection-issue-v1");
    localStorage.setItem("cam.lang", "zh-CN");
    api.offlinePayloadProbe.mockResolvedValue(PAYLOAD);
    api.usbHostStatus.mockResolvedValue({ required: true, ready: true, accountReady: true,
      capabilitiesReady: true, conflict: false, message: "本机已就绪" });
    api.initializeUsbHost.mockResolvedValue({ required: true, ready: true, accountReady: true,
      capabilitiesReady: true, conflict: false, message: "本机已就绪" });
    api.getOperationSnapshot.mockResolvedValue(null);
    api.winCheckInstallPreflight.mockResolvedValue({
      apiKeyReady: true,
    });
    api.offlinePayloadStage.mockResolvedValue(STAGE);
    api.offlinePayloadCleanup.mockResolvedValue();
    api.winStatus.mockResolvedValue({ installed: null, status: "none" });
    api.winAdopt.mockResolvedValue({ installed: null, status: "managed" });
    api.winInstallHistoricalRelease.mockResolvedValue({
      success: true,
      message: "installed",
    } as never);
    api.winLaunch.mockResolvedValue();
    api.checkCodexPayloadUpdate.mockResolvedValue({ kind: "none" });
    api.applyCodexPayloadUpdate.mockResolvedValue();
    api.installAndLaunchCcswitch.mockResolvedValue({
      available: true,
      installed: true,
      launched: true,
      sourcePath: "F:\\ccswitch\\CodexSwitch.exe",
      installedPath: "C:\\Users\\test\\AppData\\Local\\Programs\\CodexSwitch\\CodexSwitch.exe",
      copiedFiles: 5,
      accountInjected: true,
      accountInjectionStatus: "verified",
      message: "launched",
    });
    api.cancelGatewayModelProbe.mockResolvedValue(true);
    api.manageNativeModelCatalog.mockResolvedValue({
      status: "ok", modelIds: [], restartRequired: false, message: "native list",
    });
    api.gatewayModelProbe.mockResolvedValue({
      status: "connected", endpoint: "https://404token.xyz/v1", credentialFingerprint: "sha256:fixture", connectionFingerprint: "binding-fixture",
      checkedAt: 1, models: [], results: [], generatedRequests: 0, errorCode: null,
    });
    api.accountStatus.mockResolvedValue({
      bound: false,
      accountName: null,
      loggedIn: false,
      balance: null,
      usage: null,
      message: "此 U 盘尚未绑定 404token 账号",
    });
    api.capabilityPackStatus.mockResolvedValue({
      available: true,
      installed: false,
      success: false,
      coreReady: false,
      overallStatus: "failed",
      sourcePath: "F:\\content\\codex-starter-kit",
      packVersion: "1.4.0",
      skills: 0,
      agents: 0,
      runtimeReady: false,
      runtimeStatus: "unknown",
      configStatus: "unknown",
      diagnosticsPath: null,
      feishuEnabled: false,
      enabledApiServices: [],
      mediaRuntimeStatus: "unknown",
      mediaProtocolStatus: "unknown",
      mediaGatewayCatalogStatus: "not-checked",
      mediaGatewayModelCount: 0,
      mediaGatewayCatalogVerifiedAt: null,
      mediaGenerationCapability: "unknown",
      codexRestartRequired: false,
      codexRunning: false,
      message: "ready",
    });
    api.installCapabilityPack.mockResolvedValue({
      available: true,
      installed: true,
      success: true,
      coreReady: true,
      overallStatus: "ready",
      sourcePath: "F:\\content\\codex-starter-kit",
      packVersion: "1.4.0",
      skills: 55,
      agents: 7,
      runtimeReady: true,
      runtimeStatus: "ready",
      configStatus: "merged",
      diagnosticsPath: null,
      feishuEnabled: false,
      enabledApiServices: [],
      mediaRuntimeStatus: "ready",
      mediaProtocolStatus: "ready",
      mediaGatewayCatalogStatus: "verified",
      mediaGatewayModelCount: 3,
      mediaGatewayCatalogVerifiedAt: "2026-10-13T00:00:00Z",
      mediaGenerationCapability: "available",
      codexRestartRequired: false,
      codexRunning: false,
      message: "installed",
    });
    api.mediaModelCatalog.mockResolvedValue({
      models: ["gpt-image-2", "gpt-image-2.5", "grok-imagine-image", "grok-video-2", "seedance-2.0"],
      configuredSeedanceModel: null,
      configuredAgentId: null,
    });
    api.mediaModelSettings.mockResolvedValue({
      licensedCredentialAvailable: false,
      mediaGenerationAgentId: "",
      image2Model: "",
      grokImageModel: "",
      grokVideoModel: "",
      seedanceModel: "",
      minimaxVideoModel: "",
    });
    api.openLogsDir.mockResolvedValue();
    api.usbGuardStatus.mockResolvedValue(USB_GUARD);
  });

  it("loads and displays the fixed package evidence", async () => {
    renderView();
    await waitFor(() => expect(screen.getByText("26.602.40724")).toBeInTheDocument());
    expect(screen.getByText("OpenAI.Codex_x64.msix")).toBeInTheDocument();
    expect(screen.getByText("校验通过")).toBeInTheDocument();
    expect(screen.getByTestId("usb-guard-status")).toHaveTextContent("U 盘绑定已启用");
  });

  it("renders the local shell before the slow payload hash completes", async () => {
    let resolveProbe: (value: OfflinePayloadReport) => void = () => undefined;
    api.offlinePayloadProbe.mockReturnValue(
      new Promise<OfflinePayloadReport>((resolve) => {
        resolveProbe = resolve;
      }),
    );
    renderView();

    expect(await screen.findByTestId("usb-guard-status")).toHaveTextContent("U 盘绑定已启用");
    expect(screen.getByText("正在校验 U 盘安装包…")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "一键安装" })).toBeDisabled();

    resolveProbe(PAYLOAD);
    await waitFor(() => expect(screen.getByText("26.602.40724")).toBeInTheDocument());
  });

  it("opens the same local Feishu form for a connection request from Codex", async () => {
    renderView(undefined, 1);
    expect(await screen.findByLabelText("飞书 App ID")).toHaveValue("");
    expect(screen.getByLabelText("飞书 App Secret")).toHaveAttribute("type", "password");
    expect(api.installCapabilityPack).not.toHaveBeenCalled();
  });

  it("shows a spinning readiness indicator while USB authorization settles", async () => {
    let resolveProbe: (value: OfflinePayloadReport) => void = () => undefined;
    api.offlinePayloadProbe.mockReturnValue(
      new Promise<OfflinePayloadReport>((resolve) => {
        resolveProbe = resolve;
      }),
    );
    api.usbGuardStatus.mockResolvedValue({
      ...USB_GUARD,
      status: "starting",
      watchdog: "not-running",
      codexAllowed: false,
      message: "正在校验 U 盘能力包",
    });

    const { container } = renderView();

    await waitFor(() => {
      expect(screen.getByText("正在完成启动校验，完成后会自动开放安装和更新；请保持 U 盘连接。")).toBeInTheDocument();
      expect(screen.getByRole("button", { name: "一键安装" })).toBeDisabled();
    });
    expect(container.querySelector("[data-testid=offline-hero] .ring.spin")).not.toBeNull();

    resolveProbe(PAYLOAD);
    await waitFor(() => expect(screen.getByText("26.602.40724")).toBeInTheDocument());
    expect(container.querySelector("[data-testid=offline-hero] .ring.spin")).not.toBeNull();
  });

  it("refreshes startup authorization after the initial guard snapshot", async () => {
    api.usbGuardStatus
      .mockResolvedValueOnce({
        ...USB_GUARD,
        status: "starting",
        watchdog: "not-running",
        codexAllowed: false,
        message: "正在校验 U 盘能力包",
      })
      .mockResolvedValue(USB_GUARD);

    renderView();

    await waitFor(() => expect(screen.getByRole("button", { name: "一键安装" })).toBeEnabled());
    expect(screen.getByRole("button", { name: "检查并安装更新" })).toBeEnabled();
    expect(api.usbGuardStatus.mock.calls.length).toBeGreaterThanOrEqual(2);
  });

  it("ends the startup spinner on guard failure even while the payload probe is pending", async () => {
    let resolveProbe: (value: OfflinePayloadReport) => void = () => undefined;
    api.offlinePayloadProbe.mockReturnValue(new Promise<OfflinePayloadReport>((resolve) => {
      resolveProbe = resolve;
    }));
    const detail = "U 盘看门狗初始化失败：真实看门狗仍在运行，请关闭管理器后重新打开。";
    api.usbGuardStatus
      .mockResolvedValueOnce({ ...USB_GUARD, status: "starting", watchdog: "not-running", codexAllowed: false })
      .mockResolvedValue({ ...USB_GUARD, status: "initialization-failed", watchdog: "not-running", codexAllowed: false, message: detail });
    const { container } = renderView();
    await screen.findByText(detail);
    expect(screen.getByTestId("offline-hero")).toHaveTextContent("U 盘启动检查失败");
    expect(container.querySelector("[data-testid=offline-hero] .ring.spin")).toBeNull();
    expect(screen.getByRole("button", { name: "一键安装" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "检查并安装更新" })).toBeDisabled();
    resolveProbe(PAYLOAD);
    await waitFor(() => expect(screen.getByText("26.602.40724")).toBeInTheDocument());
    expect(screen.getByTestId("offline-hero")).toHaveTextContent("U 盘启动检查失败");
    expect(api.offlinePayloadStage).not.toHaveBeenCalled();
    expect(api.winLaunch).not.toHaveBeenCalled();
  });

  it("re-reads an installation after USB authorization so a stale external snapshot cannot block it", async () => {
    api.winStatus
      .mockResolvedValueOnce({ status: "external", installed: USB_PORTABLE_CODEX })
      .mockResolvedValue({ status: "managed", installed: USB_PORTABLE_CODEX });
    api.usbGuardStatus
      .mockResolvedValueOnce({
        ...USB_GUARD,
        status: "starting",
        watchdog: "not-running",
        codexAllowed: false,
      })
      .mockResolvedValue(USB_GUARD);

    renderView();

    await waitFor(() => expect(screen.getByText("此版本已经安装")).toBeInTheDocument());
    expect(screen.queryByText(/Codex 已安装在其他位置/)).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "检查并安装更新" })).toBeEnabled();
  });

  it("shows the USB content failure for a portable installation found before its bundle path was known", async () => {
    const detail = "U 盘内容校验失败：文件未列入 SHA256SUMS.txt：CodexDesktopSetup - 快捷方式.lnk";
    api.winStatus.mockResolvedValue({ status: "managed", installed: USB_PORTABLE_CODEX });
    api.usbGuardStatus
      .mockResolvedValueOnce({ ...USB_GUARD, status: "starting", bundlePath: null, codexAllowed: false })
      .mockResolvedValue({ ...USB_GUARD, status: "restricted", watchdog: "not-running", codexAllowed: false,
        revocationState: "local_invalid", codexBlockReason: detail, message: "restricted" });
    renderView();
    expect(await screen.findByText(detail)).toBeInTheDocument();
    expect(screen.queryByText(/Codex 已安装在其他位置/)).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "启动 Codex" })).not.toBeInTheDocument();
    expect(api.winLaunch).not.toHaveBeenCalled();
  });

  it.each(["authorized", "starting"])("reopens the matching installed USB without probing the MSIX (%s)", async (initial) => {
    api.winStatus.mockResolvedValue({ status: "external", installed: USB_PORTABLE_CODEX, usbPayloadVersion: PAYLOAD.codexDesktopVersion });
    if (initial === "starting") {
      api.usbGuardStatus.mockResolvedValueOnce({ ...USB_GUARD, status: "starting", watchdog: "not-running", codexAllowed: false });
    }
    renderView();
    await waitFor(() => expect(screen.getByRole("button", { name: "启动 Codex" })).toBeEnabled());
    expect(screen.queryByRole("button", { name: "一键安装" })).not.toBeInTheDocument();
    expect(screen.queryByText("校验通过")).not.toBeInTheDocument();
    expect(api.offlinePayloadProbe).not.toHaveBeenCalled();
    expect(api.offlinePayloadStage).not.toHaveBeenCalled();
  });

  it("uses the status returned after a slow USB authorization transition", async () => {
    const installedStatus = { status: "managed" as const, installed: USB_PORTABLE_CODEX, usbPayloadVersion: PAYLOAD.codexDesktopVersion };
    let onReady: (() => void) | undefined;
    listenMock.mockImplementation(async (event, handler) => {
      if (event === "usb-guard://initialized") onReady = () => handler({ event, id: 0, payload: undefined as never });
      return () => {};
    });
    const starting = { ...USB_GUARD, status: "starting" as const, codexAllowed: false };
    let finish!: (value: typeof installedStatus) => void;
    api.winStatus.mockResolvedValueOnce({ ...installedStatus, status: "external",
      installed: { ...USB_PORTABLE_CODEX, appVersionUnavailable: true } })
      .mockReturnValueOnce(new Promise((resolve) => { finish = resolve; }));
    api.usbGuardStatus.mockResolvedValueOnce(starting).mockResolvedValueOnce(starting).mockResolvedValue(USB_GUARD);
    renderView();
    await waitFor(() => expect(api.usbGuardStatus).toHaveBeenCalledTimes(2));
    act(() => onReady?.());
    await waitFor(() => expect(api.winStatus).toHaveBeenCalledTimes(2));
    finish(installedStatus);
    await waitFor(() => expect(screen.getByRole("button", { name: "启动 Codex" })).toBeEnabled());
    expect(api.offlinePayloadProbe).not.toHaveBeenCalled();
    expect(api.offlinePayloadStage).not.toHaveBeenCalled();
  });

  it("enables launch after authorization even when the first snapshot had no payload version", async () => {
    let onReady: (() => void) | undefined;
    listenMock.mockImplementation(async (event, handler) => {
      if (event === "usb-guard://initialized") onReady = () => handler({ event, id: 0, payload: undefined as never });
      return () => {};
    });
    let guard: UsbGuardStatus = { ...USB_GUARD, status: "starting", bundlePath: null, codexAllowed: false };
    api.usbGuardStatus.mockImplementation(async () => guard);
    api.winStatus.mockResolvedValueOnce({ status: "managed", installed: USB_PORTABLE_CODEX })
      .mockResolvedValue({ status: "managed", installed: USB_PORTABLE_CODEX, usbPayloadVersion: PAYLOAD.codexDesktopVersion });
    api.offlinePayloadProbe.mockRejectedValueOnce(new Error("startup pending"));
    renderView();
    await waitFor(() => expect(api.offlinePayloadProbe).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(onReady).toBeDefined());
    guard = USB_GUARD;
    act(() => onReady?.());
    await userEvent.click(await screen.findByRole("button", { name: "启动 Codex" }));
    await waitFor(() => expect(api.winLaunch).toHaveBeenCalledTimes(1));
    expect(api.offlinePayloadStage).not.toHaveBeenCalled();
  });

  it.each([
    { usbPayloadVersion: "99.0.0" },
    { usbPayloadVersion: PAYLOAD.codexDesktopVersion, recoveryPending: true },
  ])("keeps the full probe for different versions and interrupted installation (%j)", async (fields) => {
    api.winStatus.mockResolvedValue({ status: "managed", installed: USB_PORTABLE_CODEX, ...fields });
    renderView();
    await waitFor(() => expect(api.offlinePayloadProbe).toHaveBeenCalledTimes(1));
    expect(api.offlinePayloadStage).not.toHaveBeenCalled();
  });

  it("opens an authorized Claude desktop while the separate Codex media check is pending", async () => {
    api.winStatus.mockResolvedValue({ status: "managed", installed: USB_PORTABLE_CODEX, usbClaudeIncluded: true });
    let finish!: (value: OfflinePayloadReport) => void;
    api.offlinePayloadProbe.mockReturnValue(new Promise((resolve) => { finish = resolve; }));
    renderView();
    expect(await screen.findByRole("button", { name: /正在确认已安装版本/ })).toBeDisabled();
    await userEvent.click(await screen.findByRole("button", { name: "启动 Claude" }));
    expect(api.usbClaudeOpen).toHaveBeenCalledTimes(1);
    expect(api.usbClaudePrepare).not.toHaveBeenCalled();
    expect(api.offlinePayloadStage).not.toHaveBeenCalled();
    finish(PAYLOAD);
    await waitFor(() => expect(screen.getByRole("button", { name: "启动 Codex" })).toBeEnabled());
  });

  it("shows an existing program is being checked while the package probe is pending", async () => {
    api.winStatus.mockResolvedValue({ status: "managed", installed: USB_PORTABLE_CODEX });
    let finish!: (value: OfflinePayloadReport) => void;
    api.offlinePayloadProbe.mockReturnValue(new Promise((resolve) => { finish = resolve; }));
    renderView();
    expect(await screen.findByRole("button", { name: /正在确认已安装版本/ })).toBeDisabled();
    expect(screen.queryByRole("button", { name: "一键安装" })).not.toBeInTheDocument();
    finish(PAYLOAD);
    await waitFor(() => expect(screen.getByRole("button", { name: "启动 Codex" })).toBeEnabled());
    expect(api.offlinePayloadStage).not.toHaveBeenCalled();
  });

  it("reopens a healthy installation with one installed-program read per mount", async () => {
    api.winStatus.mockResolvedValue({ status: "managed", installed: USB_PORTABLE_CODEX });
    const first = renderView();
    await waitFor(() => expect(screen.getByRole("button", { name: "启动 Codex" })).toBeEnabled());
    first.unmount();
    renderView();
    await waitFor(() => expect(screen.getByRole("button", { name: "启动 Codex" })).toBeEnabled());
    expect(api.winStatus).toHaveBeenCalledTimes(2);
    expect(api.offlinePayloadStage).not.toHaveBeenCalled();
    expect(api.winInstallHistoricalRelease).not.toHaveBeenCalled();
  });

  it.each([PAYLOAD.packageVersion, PAYLOAD.codexDesktopVersion])(
    "keeps an unreadable desktop version separate from a package version of %s",
    async (version) => {
      api.winStatus.mockResolvedValue({ status: "managed", installed: {
        ...USB_PORTABLE_CODEX, version, appVersionUnavailable: true,
      } });
      renderView();
      const retry = await screen.findByRole("button", { name: "重新读取版本" });
      expect(screen.queryByRole("button", { name: "一键安装" })).not.toBeInTheDocument();
      expect(screen.queryByRole("button", { name: "启动 Codex" })).not.toBeInTheDocument();

      api.winStatus.mockResolvedValue({ status: "managed", installed: USB_PORTABLE_CODEX });
      await userEvent.click(retry);
      await waitFor(() => expect(screen.getByRole("button", { name: "启动 Codex" })).toBeEnabled());
      expect(api.offlinePayloadProbe).toHaveBeenCalledTimes(1);
      expect(api.winCheckInstallPreflight).not.toHaveBeenCalled();
      expect(api.offlinePayloadStage).not.toHaveBeenCalled();
    },
  );

  it.each([
    [false, "启动 Codex"],
    [true, "重新读取版本"],
  ] as const)("rechecks a stale install button before staging (unavailable=%s)", async (unavailable, action) => {
    renderView();
    const install = await screen.findByRole("button", { name: "一键安装" });
    await waitFor(() => expect(install).toBeEnabled());
    api.winStatus.mockResolvedValue({ status: "managed", installed: {
      ...USB_PORTABLE_CODEX, appVersionUnavailable: unavailable,
    } });
    await userEvent.click(install);
    await waitFor(() => expect(screen.getByRole("button", { name: action })).toBeEnabled());
    expect(api.winCheckInstallPreflight).not.toHaveBeenCalled();
    expect(api.offlinePayloadStage).not.toHaveBeenCalled();
    expect(api.winInstallHistoricalRelease).not.toHaveBeenCalled();
  });

  it("does not claim Codex is installed until signed authorization is live", async () => {
    api.winStatus.mockResolvedValue({
      status: "managed",
      installed: USB_PORTABLE_CODEX,
    });
    api.usbGuardStatus.mockResolvedValue({
      ...USB_GUARD,
      signed: true,
      codexAllowed: false,
      codexBlockReason: "授权看门狗未运行",
    });

    renderView();
    await waitFor(() => expect(screen.getByText("安装包已准备好")).toBeInTheDocument());
    expect(screen.queryByText("此版本已经安装")).not.toBeInTheDocument();
    expect(screen.queryByText("安装位置")).not.toBeInTheDocument();
  });

  it("keeps install and launch available without an upstream model proof", async () => {
    api.winStatus.mockResolvedValue({ status: "managed", installed: USB_PORTABLE_CODEX });
    renderView();

    await waitFor(() => expect(screen.getByRole("button", { name: "启动 Codex" })).toBeEnabled());
    expect(screen.getByRole("button", { name: "打开 Codex Switch" })).toBeEnabled();
    expect(api.gatewayModelProbe).not.toHaveBeenCalled();
    expect(api.manageNativeModelCatalog).not.toHaveBeenCalled();
  });

  it("opens model management from the home page only after an explicit click", async () => {
    const user = userEvent.setup();
    api.winStatus.mockResolvedValue({ status: "managed", installed: USB_PORTABLE_CODEX });
    renderView();
    await screen.findByRole("button", { name: "启动 Codex" });
    expect(api.gatewayModelProbe).not.toHaveBeenCalled();
    expect(api.manageNativeModelCatalog).not.toHaveBeenCalled();

    const manageModels = screen.getByRole("button", { name: "管理模型" });
    const uninstall = screen.getByRole("button", { name: "卸载 Codex 与 CCSwitch" });
    expect(manageModels.compareDocumentPosition(uninstall) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();

    await user.click(manageModels);
    await screen.findByRole("heading", { name: "管理模型" });
    await waitFor(() => expect(api.manageNativeModelCatalog).toHaveBeenCalledWith({ operation: "state" }));
    await waitFor(() => expect(api.gatewayModelProbe).toHaveBeenCalledTimes(1));
    expect(api.gatewayModelProbe.mock.calls[0]?.[0]).toMatchObject({ selectedModelIds: [], costConsent: false });
  });

  it("disables the initial install action for an unsigned USB", async () => {
    api.usbGuardStatus.mockResolvedValue({
      ...USB_GUARD,
      signed: false,
      codexAllowed: false,
      signatureState: "unsigned-development",
    });

    renderView();
    await waitFor(() => expect(screen.getByRole("button", { name: "一键安装" })).toBeDisabled());
  });

  it("fails closed when the initial USB Guard status query fails", async () => {
    api.usbGuardStatus.mockRejectedValue(new Error("status unavailable"));

    renderView();
    await waitFor(() => expect(screen.getByRole("button", { name: "一键安装" })).toBeDisabled());
    expect(api.winInstallHistoricalRelease).not.toHaveBeenCalled();
  });

  it("shows the USB recheck countdown reported by the helper", async () => {
    api.usbGuardStatus.mockResolvedValue({
      ...USB_GUARD,
      status: "grace",
      countdownSeconds: 60,
      message: "暂时无法复核授权 U 盘",
    });
    renderView();
    await waitFor(() => expect(screen.getByTestId("usb-guard-status")).toHaveTextContent("60s"));
    expect(screen.getByTestId("usb-guard-status")).toHaveTextContent("正在重新核验 U 盘");
  });

  it.each([
    {dual: false, existing: false, hostReady: true, deploys: true},
    {dual: true, existing: false, hostReady: false, deploys: true},
    {dual: true, existing: true, hostReady: true, deploys: true},
    {dual: true, existing: true, hostReady: false, deploys: true},
    {dual: true, existing: true, hostReady: true, deploys: false},
  ])("updates the Codex program independently of host setup (%o)", async ({dual, existing, hostReady, deploys}) => {
    const user = userEvent.setup();
    const nextPayload: OfflinePayloadReport = {
      ...PAYLOAD,
      codexDesktopVersion: "26.700.1",
      packageVersion: "26.700.1.0",
      releaseTag: "local-signed-26.700.1",
    };
    const nextStage: OfflineStageReport = {
      ...STAGE,
      payload: nextPayload,
      sha256: "b".repeat(64),
      stagedPath: "C:\\Temp\\CodexDesktopInstaller\\OpenAI.Codex_updated.msix",
    };
    const updateInfo: UpdateInfo = {
      channel: "codex",
      currentVersion: PAYLOAD.codexDesktopVersion,
      latestVersion: nextPayload.codexDesktopVersion,
      releaseNotes: null,
      sizeBytes: nextPayload.size,
      requiresRestart: false,
      payload: {},
    };
    api.usbGuardStatus.mockResolvedValue({ ...USB_GUARD, signed: true });
    api.checkCodexPayloadUpdate.mockResolvedValue({ kind: "available", info: updateInfo });
    api.offlinePayloadProbe.mockResolvedValueOnce(PAYLOAD).mockResolvedValue(nextPayload);
    api.offlinePayloadStage.mockResolvedValue(nextStage);
    api.usbHostStatus.mockResolvedValue({required:true, ready:hostReady, accountReady:true,
      capabilitiesReady:hostReady, conflict:false, message:hostReady ? "ready" : "核心能力尚未准备完成"});
    api.winStatus.mockResolvedValue(existing ? {...installedDual, usbPayloadVersion: undefined} : {installed:null, status:"none", usbClaudeIncluded:dual});
    api.winInstallHistoricalRelease.mockImplementationOnce(async () => {
      if (deploys) api.winStatus.mockResolvedValue({...installedDual, usbClaudeIncluded:dual,
        installed:{...USB_PORTABLE_CODEX, version:nextPayload.codexDesktopVersion}});
      return {success:deploys, message:deploys ? "installed" : "fixture deployment failure"} as never;
    });
    if (!hostReady) api.installCapabilityPack.mockRejectedValue(new Error("fixture registration failure"));

    renderView();
    if (dual) api.usbClaudeCheckUpdate.mockRejectedValueOnce(new Error("Claude source unavailable"));
    const update = await screen.findByTestId("codex-payload-update");
    expect(update).toBeEnabled();
    await user.click(update);
    if (dual) await waitFor(() => expect(api.usbClaudeCheckUpdate).toHaveBeenCalledTimes(1));
    else expect(await screen.findByRole("heading", {name:"更新 Codex 到 26.700.1？"})).toBeVisible();
    expect(api.usbClaudeUpdate).not.toHaveBeenCalled();
    await user.click(await screen.findByRole("button", {name: dual ? "更新 Codex" : /^更新$/}));

    await waitFor(() => expect(api.checkCodexPayloadUpdate).toHaveBeenCalledTimes(1));
    expect(api.applyCodexPayloadUpdate).toHaveBeenCalledWith(updateInfo);
    await waitFor(() => expect(api.winInstallHistoricalRelease).toHaveBeenCalledTimes(1));
    expect(api.winInstallHistoricalRelease.mock.calls[0]?.[0]).toMatchObject({
      version: nextPayload.codexDesktopVersion,
      localPath: nextStage.stagedPath,
    });
    const notice = !deploys ? /U 盘安装包已更新，但程序部署未完成/ : /Codex 已更新到最新版/;
    expect((await screen.findAllByText(notice)).length).toBeGreaterThan(0);
    if (deploys && !hostReady) {
      expect(await screen.findByRole("button", {name:"启动 Codex"})).toBeEnabled();
      expect(await screen.findByText(/部分工具或技能待修复/)).toBeVisible();
    }
    expect(api.installCapabilityPack).toHaveBeenCalledTimes(deploys && !existing ? 1 : 0);
    expect(api.installAndLaunchCcswitch).toHaveBeenCalledTimes(deploys && !existing ? 1 : 0);
    expect(api.usbClaudeUpdate).not.toHaveBeenCalled();
    expect(api.usbClaudePrepare).not.toHaveBeenCalled();
  });

  it("does not report up to date when a payload source check is incomplete", async () => {
    const user = userEvent.setup();
    api.usbGuardStatus.mockResolvedValue({ ...USB_GUARD, signed: true });
    const message = "Codex 更新检查未完成：部分更新源不可用，暂不能确认是否为最新版";
    api.checkCodexPayloadUpdate.mockResolvedValue({ kind: "unavailable", message });

    renderView();
    await user.click(await screen.findByRole("button", { name: "检查并安装更新" }));
    await waitFor(() => expect(api.checkCodexPayloadUpdate).toHaveBeenCalledTimes(1));
    expect(screen.queryByText("Codex 安装包已是最新版。")).not.toBeInTheDocument();
    expect(api.applyCodexPayloadUpdate).not.toHaveBeenCalled();
    await user.click(screen.getByRole("button", { name: "查看详情" }));
    expect(screen.getByText(message)).toBeInTheDocument();
  });

  it("uses the same full-screen progress view while the USB update payload downloads", async () => {
    const user = userEvent.setup();
    let payloadProgressHandler: ((event: { payload: unknown }) => void) | null = null;
    listenMock.mockImplementation((event: string, handler: unknown) => {
      if (event === "payload-update-progress") {
        payloadProgressHandler = handler as (event: { payload: unknown }) => void;
      }
      return Promise.resolve(() => {});
    });
    const updateInfo: UpdateInfo = {
      channel: "codex",
      currentVersion: PAYLOAD.codexDesktopVersion,
      latestVersion: "26.700.1",
      releaseNotes: null,
      sizeBytes: 4096,
      requiresRestart: false,
      payload: {},
    };
    api.usbGuardStatus.mockResolvedValue({ ...USB_GUARD, signed: true });
    api.checkCodexPayloadUpdate.mockResolvedValue({ kind: "available", info: updateInfo });
    api.applyCodexPayloadUpdate.mockImplementation(() => new Promise(() => {}));

    renderView();
    await user.click(await screen.findByRole("button", { name: "检查并安装更新" }));
    await user.click(await screen.findByRole("button", { name: /^更新$/ }));

    await waitFor(() => {
      expect(screen.getByTestId("install-progress-bar")).toBeInTheDocument();
      expect(screen.queryByRole("button", { name: "暂停" })).not.toBeInTheDocument();
      expect(screen.queryByRole("button", { name: "取消" })).not.toBeInTheDocument();
    });
    expect(payloadProgressHandler).not.toBeNull();
    const emitPayloadProgress = payloadProgressHandler as unknown as (
      event: { payload: unknown },
    ) => void;
    emitPayloadProgress({
      payload: { phase: "download", bytesDone: 2048, bytesTotal: 4096 },
    });
    await waitFor(() =>
      expect(screen.getByTestId("install-progress-bar")).toHaveAttribute(
        "aria-valuenow",
        "50",
      ),
    );
  });

  it("rechecks once when the confirmed Codex update becomes stale", async () => {
    const user = userEvent.setup();
    const firstInfo: UpdateInfo = {
      channel: "codex",
      currentVersion: PAYLOAD.codexDesktopVersion,
      latestVersion: "26.700.1",
      releaseNotes: null,
      sizeBytes: PAYLOAD.size,
      requiresRestart: false,
      payload: {},
    };
    const refreshedInfo: UpdateInfo = {
      ...firstInfo,
      latestVersion: "26.700.2",
    };
    api.usbGuardStatus.mockResolvedValue({ ...USB_GUARD, signed: true });
    api.checkCodexPayloadUpdate
      .mockResolvedValueOnce({ kind: "available", info: firstInfo })
      .mockResolvedValueOnce({ kind: "available", info: refreshedInfo });
    api.applyCodexPayloadUpdate.mockRejectedValueOnce({
      code: "stale_expectation",
      message: "远端 Codex 更新信息已变化（发布版本身份已变化），请重新检查后再确认。",
    });

    renderView();
    await user.click(await screen.findByRole("button", { name: "检查并安装更新" }));
    await user.click(await screen.findByRole("button", { name: /^更新$/ }));

    await waitFor(() => expect(api.checkCodexPayloadUpdate).toHaveBeenCalledTimes(2));
    expect(api.applyCodexPayloadUpdate).toHaveBeenCalledTimes(1);
    expect(
      await screen.findByRole("heading", { name: "更新 Codex 到 26.700.2？" }),
    ).toBeInTheDocument();
    expect(await screen.findByText(/已刷新到 26\.700\.2/)).toBeInTheDocument();
  });

  it("keeps the update entry visible but disabled for an unsigned development USB", async () => {
    api.usbGuardStatus.mockResolvedValue({
      ...USB_GUARD,
      signed: false,
      codexAllowed: false,
      signatureState: "unsigned-development",
      codexBlockReason: "未签名开发许可证不能执行 Codex 操作",
      message: "U 盘已验证（开发许可证未签名），看门狗运行中",
    });
    renderView();
    const update = await screen.findByRole("button", { name: "检查并安装更新" });
    expect(update).toBeDisabled();
    expect(screen.getByText(/需要已配置签名许可证/)).toBeInTheDocument();
  });

  it("installs the local USB payload and components when the gateway is unreachable", async () => {
    const user = userEvent.setup();
    api.winCheckInstallPreflight.mockResolvedValue({
      apiKeyReady: true,
    });
    api.winInstallHistoricalRelease.mockImplementation(async () => {
      api.winStatus.mockResolvedValue({ status: "managed", installed: USB_PORTABLE_CODEX });
      return { success: true, message: "installed" } as never;
    });
    api.mediaModelCatalog.mockRejectedValueOnce(new Error("offline fixture"));
    renderView();

    await user.click(await screen.findByRole("button", { name: "一键安装" }));

    await screen.findByRole("button", { name: "启动 Codex" });
    expect(api.offlinePayloadStage).toHaveBeenCalledTimes(1);
    expect(api.winInstallHistoricalRelease).toHaveBeenCalledTimes(1);
    expect(api.installCapabilityPack).toHaveBeenCalledTimes(1);
    expect(api.installAndLaunchCcswitch).toHaveBeenCalledTimes(1);
  });

  it("shows a completed local package track before extraction emits progress", async () => {
    api.winInstallHistoricalRelease.mockImplementation(() => new Promise(() => {}));
    renderView();

    await userEvent.click(await screen.findByRole("button", { name: "一键安装" }));

    const downloadProgress = await screen.findByTestId("download-progress-bar");
    expect(downloadProgress).toHaveAttribute("aria-valuetext", "本地安装包已就绪");
    expect(downloadProgress.querySelector(".bar-fill")).not.toHaveClass("indeterminate");
    expect(screen.getByTestId("install-progress-bar").querySelectorAll(".install-stage-segment")).toHaveLength(4);
  });

  it("shows the dual-install preflight, local staging and live extraction details in sequence", async () => {
    let approveBinding!: (binding: { apiKeyReady: boolean }) => void;
    let finishStaging!: (stage: OfflineStageReport) => void;
    let sendProgress!: (event: { payload: unknown }) => void;
    listenMock.mockImplementation((event, handler) => {
      if (event === "win://download-progress") sendProgress = handler as typeof sendProgress;
      return Promise.resolve(() => {});
    });
    api.winStatus.mockResolvedValue({ status: "none", installed: null, usbClaudeIncluded: true });
    api.winCheckInstallPreflight.mockImplementation(() => new Promise(resolve => { approveBinding = resolve; }));
    api.offlinePayloadStage.mockImplementation(() => new Promise(resolve => { finishStaging = resolve; }));
    api.winInstallHistoricalRelease.mockImplementation(() => new Promise(() => {}));
    renderView();
    await userEvent.click(await screen.findByRole("button", { name: "一键安装 Codex 和 Claude" }));
    expect(await screen.findByText("正在检查此 U 盘绑定的账号")).toBeVisible();
    approveBinding({ apiKeyReady: true });
    expect(await screen.findByText("正在准备本地 Codex 安装包并核验签名")).toBeVisible();
    finishStaging(STAGE);
    await waitFor(() => expect(api.winInstallHistoricalRelease).toHaveBeenCalledTimes(1));
    sendProgress({ payload: { source: "U盘文件解压", phase: "applying", downloaded: 35 * 1048576, total: 100 * 1048576 } });
    expect(await screen.findByText("正在解压程序文件 · 35%")).toBeVisible();
    expect(screen.getByText("35.0 MB / 100.0 MB")).toBeVisible();
    expect(screen.queryByText("正在准备本地 Codex 安装包并核验签名")).not.toBeInTheDocument();
  });

  it("blocks the USB install before staging when the signed API key binding is missing", async () => {
    const user = userEvent.setup();
    api.winCheckInstallPreflight.mockResolvedValue({
      apiKeyReady: false,
    });
    renderView();

    await user.click(await screen.findByRole("button", { name: "一键安装" }));

    expect(await screen.findByText(/签名 U 盘没有可自动导入的 404token API Key/)).toBeInTheDocument();
    expect(api.offlinePayloadStage).not.toHaveBeenCalled();
    expect(api.winInstallHistoricalRelease).not.toHaveBeenCalled();
    expect(api.installCapabilityPack).not.toHaveBeenCalled();
  });

  it("stages the payload and launches CCSwitch without running model probes", async () => {
    const user = userEvent.setup();
    const setupOrder: string[] = [];
    localStorage.setItem("codex-usb-ccswitch-injection-issue-v1", "launch-failed");
    api.installAndLaunchCcswitch.mockImplementationOnce(async () => {
      setupOrder.push("ccswitch-launch");
      return {
        available: true,
        installed: true,
        launched: true,
        sourcePath: "F:\\ccswitch\\CodexSwitch.exe",
        installedPath: "C:\\Users\\test\\AppData\\Local\\Programs\\CodexSwitch\\CodexSwitch.exe",
        copiedFiles: 5,
        accountInjected: true,
        accountInjectionStatus: "verified",
        message: "launched",
      };
    });
    api.winStatus
      .mockResolvedValueOnce({ installed: null, status: "none" })
      .mockResolvedValueOnce({ installed: null, status: "none" })
      .mockResolvedValue({ status: "managed", installed: USB_PORTABLE_CODEX });
    renderView();
    api.offlinePayloadStage.mockResolvedValue({
      ...STAGE,
      payload: { ...STAGE.payload, releaseTag: "upstream-26.602.40724" },
    });
    await waitFor(() => expect(screen.getByRole("button", { name: "一键安装" })).toBeEnabled());
    await user.click(screen.getByRole("button", { name: "一键安装" }));
    await waitFor(() => expect(api.winInstallHistoricalRelease).toHaveBeenCalled());
    expect(api.offlinePayloadStage).toHaveBeenCalledTimes(1);
    expect(api.winInstallHistoricalRelease.mock.calls[0]?.[0]).toMatchObject({
      localPath: STAGE.stagedPath,
      version: PAYLOAD.codexDesktopVersion,
      format: "msix",
      releaseTag: "local-signed-" + PAYLOAD.codexDesktopVersion,
    });
    expect(api.winInstallHistoricalRelease.mock.calls[0]?.[1]).toBe(true);
    expect(api.winInstallHistoricalRelease.mock.calls[0]?.[5]).toBe(true);
    expect(api.winInstallHistoricalRelease.mock.calls[0]?.[6]).toBe(true);
    expect(api.offlinePayloadCleanup).toHaveBeenCalledWith(STAGE.stagedPath);
    expect(api.installCapabilityPack).toHaveBeenCalledTimes(1);
    expect(api.installCapabilityPack.mock.calls[0]?.[0]).toMatchObject({
      enableFeishu: true,
      enableMediaGeneration: true,
      persistConnections: true,
      image2Model: "gpt-image-2.5",
      grokImageModel: "grok-imagine-image",
      grokVideoModel: "grok-video-2",
      seedanceModel: "",
      mediaGatewayCatalogStatus: "verified",
      mediaGatewayModelCount: 5,
      enabledApiServices: [],
    });
    await waitFor(() => expect(api.installAndLaunchCcswitch).toHaveBeenCalledTimes(1));
    expect(setupOrder).toEqual(["ccswitch-launch"]);
    expect(api.gatewayModelProbe).not.toHaveBeenCalled();
    expect(screen.queryByText(/404token API Key 自动/)).not.toBeInTheDocument();
    expect(localStorage.getItem("codex-usb-ccswitch-injection-issue-v1")).toBeNull();
    expect(await screen.findByRole("button", { name: "启动 Codex" })).toBeEnabled();
  });

  it("keeps the capability pack installable when the media model catalog has no supported routes", async () => {
    api.winStatus
      .mockResolvedValueOnce({ installed: null, status: "none" })
      .mockResolvedValueOnce({ installed: null, status: "none" })
      .mockResolvedValue({ status: "managed", installed: USB_PORTABLE_CODEX });
    api.mediaModelCatalog.mockResolvedValueOnce({ models: ["gpt-4o", "claude-opus-4-8"] });
    renderView();
    api.offlinePayloadStage.mockResolvedValue({
      ...STAGE,
      payload: { ...STAGE.payload, releaseTag: "upstream-26.602.40724" },
    });
    await waitFor(() => expect(screen.getByRole("button", { name: "一键安装" })).toBeEnabled());
    await userEvent.setup().click(screen.getByRole("button", { name: "一键安装" }));

    await waitFor(() => expect(api.installCapabilityPack).toHaveBeenCalledTimes(1));
    expect(api.installCapabilityPack.mock.calls[0]?.[0]).toMatchObject({
      persistConnections: true,
      enableMediaGeneration: true,
      mediaGatewayCatalogStatus: "verified",
      mediaGatewayModelCount: 2,
      image2Model: "",
      grokImageModel: "",
      grokVideoModel: "",
      seedanceModel: "",
    });
    expect(await screen.findByRole("status")).toHaveTextContent(/媒体 MCP 已注册/);
  });

  it("preserves saved media selections when the catalog request fails", async () => {
    api.winStatus
      .mockResolvedValueOnce({ installed: null, status: "none" })
      .mockResolvedValueOnce({ installed: null, status: "none" })
      .mockResolvedValue({ status: "managed", installed: USB_PORTABLE_CODEX });
    api.mediaModelCatalog.mockRejectedValueOnce(new Error("offline"));
    renderView();
    api.offlinePayloadStage.mockResolvedValue({
      ...STAGE,
      payload: { ...STAGE.payload, releaseTag: "upstream-26.602.40724" },
    });
    await waitFor(() => expect(screen.getByRole("button", { name: "一键安装" })).toBeEnabled());
    await userEvent.setup().click(screen.getByRole("button", { name: "一键安装" }));

    await waitFor(() => expect(api.installCapabilityPack).toHaveBeenCalledTimes(1));
    expect(api.installCapabilityPack.mock.calls[0]?.[0]).toMatchObject({
      persistConnections: false,
      enableMediaGeneration: true,
      mediaGatewayCatalogStatus: "failed",
      image2Model: "",
    });
    expect(await screen.findByRole("status")).toHaveTextContent(/媒体 MCP 已注册/);
  });

  it("keeps an existing media MCP enabled when the catalog is unavailable but local routes are configured", async () => {
    api.winStatus
      .mockResolvedValueOnce({ installed: null, status: "none" })
      .mockResolvedValueOnce({ installed: null, status: "none" })
      .mockResolvedValue({ status: "managed", installed: USB_PORTABLE_CODEX });
    api.mediaModelCatalog.mockRejectedValueOnce(new Error("offline"));
    api.mediaModelSettings.mockResolvedValueOnce({
      licensedCredentialAvailable: true,
      mediaGenerationAgentId: "",
      image2Model: "gpt-image-2.5",
      grokImageModel: "",
      grokVideoModel: "",
      seedanceModel: "",
      minimaxVideoModel: "",
    });
    renderView();
    api.offlinePayloadStage.mockResolvedValue({
      ...STAGE,
      payload: { ...STAGE.payload, releaseTag: "upstream-26.602.40724" },
    });
    await waitFor(() => expect(screen.getByRole("button", { name: "一键安装" })).toBeEnabled());
    await userEvent.setup().click(screen.getByRole("button", { name: "一键安装" }));

    await waitFor(() => expect(api.installCapabilityPack).toHaveBeenCalledTimes(1));
    expect(api.installCapabilityPack.mock.calls[0]?.[0]).toMatchObject({
      persistConnections: false,
      enableMediaGeneration: true,
      mediaGatewayCatalogStatus: "failed",
      image2Model: "gpt-image-2.5",
    });
    expect(await screen.findByText(/继续使用已有媒体模型设置/)).toBeInTheDocument();
  });

  it("keeps a still-listed Seedance route already configured by the user", async () => {
    api.winStatus
      .mockResolvedValueOnce({ installed: null, status: "none" })
      .mockResolvedValueOnce({ installed: null, status: "none" })
      .mockResolvedValue({ status: "managed", installed: USB_PORTABLE_CODEX });
    api.mediaModelCatalog.mockResolvedValueOnce({
      models: ["seedance-2.0"],
      configuredSeedanceModel: "seedance-2.0",
      configuredAgentId: "agent-route-42",
    });
    renderView();
    api.offlinePayloadStage.mockResolvedValue({
      ...STAGE,
      payload: { ...STAGE.payload, releaseTag: "upstream-26.602.40724" },
    });
    await waitFor(() => expect(screen.getByRole("button", { name: "一键安装" })).toBeEnabled());
    await userEvent.setup().click(screen.getByRole("button", { name: "一键安装" }));

    await waitFor(() => expect(api.installCapabilityPack).toHaveBeenCalledTimes(1));
    expect(api.installCapabilityPack.mock.calls[0]?.[0]).toMatchObject({
      persistConnections: true,
      enableMediaGeneration: true,
      mediaGenerationAgentId: "agent-route-42",
      seedanceModel: "seedance-2.0",
    });
  });

  it("keeps a warning when CCSwitch receives a key but does not confirm activation", async () => {
    const user = userEvent.setup();
    api.winStatus
      .mockResolvedValueOnce({ installed: null, status: "none" })
      .mockResolvedValueOnce({ installed: null, status: "none" })
      .mockResolvedValue({ status: "managed", installed: USB_PORTABLE_CODEX });
    api.installAndLaunchCcswitch.mockResolvedValueOnce({
      available: true,
      installed: true,
      launched: true,
      sourcePath: "F:\\ccswitch\\CodexSwitch.exe",
      installedPath: "F:\\ccswitch\\CodexSwitch.exe",
      copiedFiles: 0,
      accountInjected: true,
      accountInjectionStatus: "injected",
      message: "launched without activation acknowledgement",
    });
    renderView();
    api.offlinePayloadStage.mockResolvedValue({
      ...STAGE,
      payload: { ...STAGE.payload, releaseTag: "upstream-26.602.40724" },
    });
    await waitFor(() => expect(screen.getByRole("button", { name: "一键安装" })).toBeEnabled());
    await user.click(screen.getByRole("button", { name: "一键安装" }));

    await waitFor(() => expect(api.installAndLaunchCcswitch).toHaveBeenCalledTimes(1));
    expect(await screen.findByText(/404token 自动配置状态无法确认/)).toBeInTheDocument();
    expect(localStorage.getItem("codex-usb-ccswitch-injection-issue-v1")).toBe("unconfirmed");
  });

  it("does not expose the old model diagnostics in Advanced", async () => {
    const user = userEvent.setup();
    api.winStatus.mockResolvedValue({ status: "managed", installed: USB_PORTABLE_CODEX });
    renderView();
    await screen.findByRole("button", { name: "启动 Codex" });
    await user.click(screen.getByText("高级功能"));
    expect(screen.queryByRole("button", { name: "只检查模型目录（不生成）" })).not.toBeInTheDocument();
    expect(screen.queryByTestId("gateway-model-probe")).not.toBeInTheDocument();
  });
  it("does not render an unplanned account password field in the USB home", async () => {
    renderView();
    await screen.findByText("26.602.40724");
    expect(screen.queryByPlaceholderText("输入密码")).not.toBeInTheDocument();
  });

  it("redeems a code from the compact 404token account card", async () => {
    const user = userEvent.setup();
    api.accountStatus.mockResolvedValue({
      bound: true,
      accountName: "USB-0001",
      loggedIn: true,
      balance: 100,
      usage: null,
      message: "账户信息已刷新",
    });
    api.accountRedeem.mockResolvedValue({
      bound: true,
      accountName: "USB-0001",
      loggedIn: true,
      balance: 200,
      usage: null,
      message: "充值成功,余额已更新",
    });

    renderView();
    const input = await screen.findByPlaceholderText("输入充值码");
    await waitFor(() => expect(input).toBeEnabled());
    await user.type(input, "RECHARGE-ABCD1234");
    await user.click(screen.getByRole("button", { name: "一键充值" }));

    expect(api.accountRedeem).toHaveBeenCalledWith("RECHARGE-ABCD1234");
    expect(await screen.findByText("充值成功,余额已更新")).toBeInTheDocument();
  });

  it("places the first-login password field before the recharge code", async () => {
    api.accountStatus.mockResolvedValue({
      bound: true,
      accountName: "USB-0001",
      loggedIn: false,
      balance: null,
      usage: null,
      message: "已绑定,请输入密码登录",
    });

    renderView();
    const password = await screen.findByPlaceholderText("输入 404token 密码");
    const code = await screen.findByPlaceholderText("输入充值码");
    expect(password.compareDocumentPosition(code) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(screen.getByRole("button", { name: "登录账户" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "一键充值" })).toBeDisabled();
  });

  it("stops before the USB install when the pre-install Guard recheck fails", async () => {
    const user = userEvent.setup();
    api.usbGuardStatus
      .mockResolvedValueOnce(USB_GUARD)
      .mockRejectedValueOnce(new Error("status unavailable"));

    renderView();
    await user.click(await screen.findByRole("button", { name: "一键安装" }));

    await waitFor(() => expect(api.winInstallHistoricalRelease).not.toHaveBeenCalled());
    expect(api.installCapabilityPack).not.toHaveBeenCalled();
  });

  it("rechecks USB authorization before staging and reports a readiness issue", async () => {
    const user = userEvent.setup();
    // First call: initial shell; second call: post-probe refresh; third call:
    // the action-boundary preflight intentionally fails.
    api.usbGuardStatus.mockReset();
    api.usbGuardStatus
      .mockResolvedValueOnce(USB_GUARD)
      .mockResolvedValueOnce(USB_GUARD)
      .mockRejectedValueOnce(new Error("status unavailable"))
      .mockResolvedValue(USB_GUARD);

    renderView();
    await user.click(await screen.findByRole("button", { name: "一键安装" }));

    await waitFor(() =>
      expect(screen.getByText("U 盘授权尚未就绪，请保持 U 盘连接并稍后重试。")).toBeInTheDocument(),
    );
    expect(api.offlinePayloadStage).not.toHaveBeenCalled();
    expect(api.winInstallHistoricalRelease).not.toHaveBeenCalled();
  });

  it("reports a Codex configuration conflict separately from core capability readiness", async () => {
    const user = userEvent.setup();
    api.winStatus
      .mockResolvedValueOnce({ installed: null, status: "none" })
      .mockResolvedValueOnce({ installed: null, status: "none" })
      .mockResolvedValue({
        status: "managed",
        installed: USB_PORTABLE_CODEX,
      });
    api.installCapabilityPack.mockResolvedValueOnce({
      available: true,
      installed: true,
      success: false,
      coreReady: true,
      overallStatus: "partial",
      sourcePath: "F:\\content\\codex-starter-kit",
      packVersion: "1.4.0",
      skills: 55,
      agents: 7,
      runtimeReady: true,
      runtimeStatus: "ready",
      configStatus: "conflict",
      diagnosticsPath: null,
      feishuEnabled: false,
      enabledApiServices: [],
      mediaRuntimeStatus: "ready",
      mediaProtocolStatus: "ready",
      mediaGatewayCatalogStatus: "verified",
      mediaGatewayModelCount: 3,
      mediaGatewayCatalogVerifiedAt: "2026-10-13T00:00:00Z",
      mediaGenerationCapability: "available",
      codexRestartRequired: false,
      codexRunning: false,
      message: "Codex 配置冲突",
    });

    renderView();
    await user.click(await screen.findByRole("button", { name: "一键安装" }));

    expect(
      await screen.findByText(
        /核心能力已就绪（55 个 Skills、7 个 Agents），但 Codex 配置存在冲突\/需确认。/,
      ),
    ).toBeInTheDocument();
  });

  it("reports runtime repair when runtime and configuration both need attention", async () => {
    const user = userEvent.setup();
    api.winStatus
      .mockResolvedValueOnce({ installed: null, status: "none" })
      .mockResolvedValueOnce({ installed: null, status: "none" })
      .mockResolvedValue({
        status: "managed",
        installed: USB_PORTABLE_CODEX,
      });
    api.installCapabilityPack.mockResolvedValueOnce({
      available: true,
      installed: true,
      success: false,
      coreReady: true,
      overallStatus: "partial",
      sourcePath: "F:\\content\\codex-starter-kit",
      packVersion: "1.4.0",
      skills: 55,
      agents: 7,
      runtimeReady: false,
      runtimeStatus: "failed",
      configStatus: "conflict",
      diagnosticsPath: null,
      feishuEnabled: false,
      enabledApiServices: [],
      mediaRuntimeStatus: "failed",
      mediaProtocolStatus: "unknown",
      mediaGatewayCatalogStatus: "verified",
      mediaGatewayModelCount: 3,
      mediaGatewayCatalogVerifiedAt: "2026-10-13T00:00:00Z",
      mediaGenerationCapability: "unavailable",
      codexRestartRequired: false,
      codexRunning: false,
      message: "运行时和 Codex 配置均需处理",
    });

    renderView();
    await user.click(await screen.findByRole("button", { name: "一键安装" }));

    expect(await screen.findByText(/部分运行时待修复/)).toBeInTheDocument();
    expect(screen.queryByText(/Codex 配置存在冲突\/需确认/)).not.toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "组件修复" }));
    await user.click(within(screen.getByRole("dialog")).getByRole("button", { name: "关闭" }));
    expect(screen.getByText(/部分运行时待修复/)).toBeVisible();
    await user.click(screen.getByRole("button", { name: "组件修复" }));
    await user.click(await screen.findByRole("button", { name: "安装 / 修复能力包" }));
    await waitFor(() => expect(api.installCapabilityPack).toHaveBeenCalledTimes(2));
    await user.click(within(screen.getByRole("dialog")).getByRole("button", { name: "关闭" }));
    expect(screen.queryByText(/部分运行时待修复/)).toBeNull();
  });

  it("keeps a quiet entry for capability repair and an independent CCSwitch retry", async () => {
    const user = userEvent.setup();
    renderView();
    const entry = await screen.findByRole("button", { name: "组件修复" });
    await user.click(entry);
    expect(await screen.findByRole("heading", { name: "组件修复" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "单独重试 CCSwitch" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "安装 / 修复能力包" })).toBeInTheDocument();
  });

  it("shows the structured CCSwitch command error instead of [object Object]", async () => {
    const user = userEvent.setup();
    api.installAndLaunchCcswitch.mockRejectedValueOnce({
      code: "permission",
      message: "USB 看门狗：未检测到有效 U 盘租约",
    });
    renderView();
    await user.click(await screen.findByRole("button", { name: "组件修复" }));
    await user.click(screen.getByRole("button", { name: "单独重试 CCSwitch" }));

    expect(await screen.findByText("USB 看门狗：未检测到有效 U 盘租约")).toBeInTheDocument();
    expect(screen.queryByText("[object Object]")).not.toBeInTheDocument();
  });

  it("offers a manual CCSwitch retry after Codex is already installed", async () => {
    const user = userEvent.setup();
    api.winStatus.mockResolvedValue({
      status: "managed",
      installed: USB_PORTABLE_CODEX,
    });
    renderView();
    await waitFor(() => expect(screen.getByRole("button", { name: "打开 Codex Switch" })).toBeEnabled());
    await user.click(screen.getByRole("button", { name: "打开 Codex Switch" }));
    await waitFor(() => expect(api.installAndLaunchCcswitch).toHaveBeenCalledTimes(1));
  });

  it("continues pending recovery instead of claiming an already registered package is ready", async () => {
    const user = userEvent.setup();
    const current = {
      status: "managed" as const,
      recoveryPending: true,
      installed: USB_PORTABLE_CODEX,
    };
    api.winStatus.mockResolvedValueOnce(current).mockResolvedValueOnce(current)
      .mockResolvedValue({ ...current, recoveryPending: false });
    renderView();
    const resume = await screen.findByRole("button", { name: "继续完成安装" });
    expect(screen.queryByRole("button", { name: "启动 Codex" })).not.toBeInTheDocument();
    expect(screen.queryByText("此版本已经安装")).not.toBeInTheDocument();
    await user.click(resume);
    await waitFor(() => expect(api.installAndLaunchCcswitch).toHaveBeenCalledTimes(1));
    expect(api.winInstallHistoricalRelease).toHaveBeenCalledTimes(1);
    expect(await screen.findByRole("button", { name: "启动 Codex" })).toBeEnabled();
  });

  it("retains staging and skips configuration if recovery is still pending after deployment", async () => {
    const user = userEvent.setup();
    api.winStatus.mockResolvedValueOnce({ installed: null, status: "none" })
      .mockResolvedValueOnce({ installed: null, status: "none" })
      .mockResolvedValue({
        status: "managed", recoveryPending: true,
        installed: USB_PORTABLE_CODEX,
      });
    renderView();
    await user.click(await screen.findByRole("button", { name: "一键安装" }));
    await waitFor(() => expect(screen.getByText(/上次安装或数据恢复尚未完成/)).toBeInTheDocument());
    expect(api.offlinePayloadCleanup).not.toHaveBeenCalled();
    expect(api.installAndLaunchCcswitch).not.toHaveBeenCalled();
    expect(screen.queryByRole("button", { name: "启动 Codex" })).not.toBeInTheDocument();
  });

  it("blocks a managed Codex outside the current USB bundle", async () => {
    api.winStatus.mockResolvedValue({
      status: "managed",
      installed: {
        path: "C:\\Program Files\\WindowsApps\\OpenAI.Codex",
        version: PAYLOAD.codexDesktopVersion,
        arch: "x64",
        source: "msix",
        packageFamilyName: "OpenAI.Codex_2p2nqsd0c76g0",
        packageVolume: "C:\\",
      },
    });
    renderView();
    await waitFor(() => expect(screen.getByRole("status")).toHaveTextContent(/Codex 已安装在其他位置/));
    expect(screen.queryByRole("button", { name: "一键安装" })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "启动 Codex" })).not.toBeInTheDocument();
  });

  it("honors an explicit program repair when the desktop version stays unreadable", async () => {
    api.winStatus.mockResolvedValue({ status: "managed", installed: {
      ...USB_PORTABLE_CODEX, version: PAYLOAD.packageVersion, appVersionUnavailable: true,
    } });
    api.winInstallHistoricalRelease.mockImplementation(async () => {
      api.winStatus.mockResolvedValue({ status: "managed", installed: USB_PORTABLE_CODEX });
      return { success: true, message: "repaired" } as never;
    });
    renderView();
    await screen.findByRole("button", { name: "重新读取版本" });
    await userEvent.click(screen.getByRole("button", { name: "重新校验并修复程序" }));
    await waitFor(() => expect(screen.getByRole("button", { name: "启动 Codex" })).toBeEnabled());
    expect(api.offlinePayloadStage).toHaveBeenCalledTimes(1);
    expect(api.winInstallHistoricalRelease).toHaveBeenCalledTimes(1);
  });

  it("can repair the same USB version and keeps recovery evidence after CCSwitch starts", async () => {
    const user = userEvent.setup();
    const current = {
      status: "managed" as const,
      installed: USB_PORTABLE_CODEX,
    };
    api.winStatus.mockResolvedValue(current);
    api.winInstallHistoricalRelease.mockResolvedValue({
      success: true,
      message: "原数据已恢复；新注册数据备份保留在 C:\\Recovery\\new-state",
    } as never);
    renderView();
    const repair = await screen.findByRole("button", { name: "重新校验并修复程序" });
    await user.click(repair);
    await waitFor(() => expect(api.winInstallHistoricalRelease).toHaveBeenCalledTimes(1));
    expect(api.winInstallHistoricalRelease.mock.calls[0]?.[2]).toMatchObject({
      currentPath: current.installed.path,
      currentVersion: PAYLOAD.codexDesktopVersion,
      currentSource: "portable",
    });
    await waitFor(() => expect(api.installAndLaunchCcswitch).toHaveBeenCalledTimes(1));
    await user.click(screen.getByText("高级功能"));
    await user.click(screen.getByText("安装／修复详情与备份位置"));
    expect(screen.getByText(/新注册数据备份保留在 C:/)).toBeVisible();
  });

  it("surfaces a missing or invalid bundle without offering install", async () => {
    api.offlinePayloadProbe.mockRejectedValue(new Error("manifest missing"));
    renderView();
    await waitFor(() => expect(screen.getByText(/安装前检查未通过/)).toBeInTheDocument());
    expect(screen.queryByRole("button", { name: "一键安装" })).not.toBeInTheDocument();
  });

  it("keeps cleanup accessible after a status probe fails without claiming the payload is missing", async () => {
    const user = userEvent.setup();
    const uninstall = vi.fn();
    api.winStatus.mockRejectedValueOnce(new Error("AppX query access denied"));
    renderView(uninstall);
    await screen.findByText(/安装前检查未通过/);
    expect(screen.queryByText(/未找到离线载荷/)).not.toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: /卸载 Codex 与 CCSwitch/ }));
    expect(uninstall).toHaveBeenCalledTimes(1);
  });

  it("retains staged evidence if successful deployment returns a non-bundle path", async () => {
    const user = userEvent.setup();
    api.winStatus
      .mockResolvedValueOnce({ installed: null, status: "none" })
      .mockResolvedValueOnce({ installed: null, status: "none" })
      .mockResolvedValue({ status: "managed", installed: {
        path: "C:\\Program Files\\WindowsApps\\OpenAI.Codex",
        version: PAYLOAD.codexDesktopVersion, source: "msix", arch: "x64",
        packageFamilyName: "OpenAI.Codex_2p2nqsd0c76g0", packageVolume: "C:\\",
      } });
    renderView();
    await user.click(await screen.findByRole("button", { name: "一键安装" }));
    await screen.findByText(/暂存文件已保留/);
    expect(api.offlinePayloadCleanup).not.toHaveBeenCalled();
    expect(api.installAndLaunchCcswitch).not.toHaveBeenCalled();
  });

  it("uses the current package for a different version within the same authorized USB root", async () => {
    api.winStatus.mockResolvedValue({
      status: "managed",
      installed: {
        path: USB_PORTABLE_CODEX.path,
        version: "26.700.1",
        arch: "x64",
        source: "portable",
        packageFamilyName: "OpenAI.Codex_2p2nqsd0c76g0",
      },
    });
    api.winInstallHistoricalRelease.mockImplementation(async () => {
      api.winStatus.mockResolvedValue({ status: "managed", installed: USB_PORTABLE_CODEX });
      return { success: true, message: "replaced" } as never;
    });
    renderView();
    await userEvent.click(await screen.findByRole("button", { name: "一键安装" }));
    await screen.findByRole("button", { name: "启动 Codex" });
    expect(api.winInstallHistoricalRelease).toHaveBeenCalledTimes(1);
  });

  it("blocks an external MSIX install without mutating it", async () => {
    const external = {
      status: "external" as const,
      installed: {
        path: "C:\\Program Files\\WindowsApps\\OpenAI.Codex",
        version: PAYLOAD.codexDesktopVersion,
        arch: "x64" as const,
        source: "msix" as const,
        packageFamilyName: "OpenAI.Codex_2p2nqsd0c76g0",
        packageVolume: "C:\\",
      },
    };
    api.winStatus
      .mockResolvedValue(external);
    renderView();
    await waitFor(() => expect(screen.getByRole("status")).toHaveTextContent(/其他来源已安装的 Codex/));
    expect(screen.queryByRole("button", { name: "一键安装" })).not.toBeInTheDocument();
    expect(api.winInstallHistoricalRelease).not.toHaveBeenCalled();
  });

  it("initializes a new computer without staging or reinstalling the USB program", async () => {
    api.winStatus.mockResolvedValue({ installed: USB_PORTABLE_CODEX, status: "managed" });
    api.winLaunch.mockRejectedValueOnce({ code: "usb_host_not_ready", message: "本机待初始化" });
    api.usbHostStatus.mockResolvedValue({ required: true, ready: false, accountReady: false,
      capabilitiesReady: false, conflict: false, message: "程序已安装，本机账号尚未初始化" });
    renderView();
    await userEvent.click(await screen.findByRole("button", { name: "启动 Codex" }));
    await waitFor(() => expect(api.winLaunch).toHaveBeenCalledTimes(2));
    expect(api.initializeUsbHost).toHaveBeenCalledWith(true);
    expect(api.offlinePayloadStage).not.toHaveBeenCalled();
    expect(api.winInstallHistoricalRelease).not.toHaveBeenCalled();
  });

  it("shows four installation segments and local browser detail during host recovery without a download track", async () => {
    let handler: ((event: { payload: unknown }) => void) | undefined;
    listenMock.mockImplementation((event: string, callback: unknown) => {
      if (event === "capability-pack://progress") handler = callback as typeof handler;
      return Promise.resolve(() => {});
    });
    api.winStatus.mockResolvedValue({ installed: USB_PORTABLE_CODEX, status: "managed" });
    api.winLaunch.mockRejectedValueOnce({ code: "usb_host_not_ready", message: "本机待初始化" });
    api.usbHostStatus.mockResolvedValue({ required: true, ready: false, accountReady: true,
      capabilitiesReady: false, conflict: false, message: "程序已安装，本机核心能力尚未准备完成" });
    api.initializeUsbHost.mockImplementation(() => new Promise(() => {}));
    renderView();
    await userEvent.click(await screen.findByRole("button", { name: "启动 Codex" }));
    const progress = await screen.findByTestId("install-progress-bar");
    expect(progress.querySelectorAll(".install-stage-segment")).toHaveLength(4);
    expect(progress.querySelectorAll('[data-state="complete"]')).toHaveLength(3);
    expect(progress.querySelectorAll('[data-state="active"]')).toHaveLength(1);
    expect(screen.queryByTestId("download-progress-bar")).not.toBeInTheDocument();
    expect(handler).toBeDefined();
    handler!({ payload: "runtime.hyperframes" });
    await screen.findByText("正在从本地部署 HyperFrames CLI 和依赖…");
    expect(progress).toHaveAttribute("aria-valuenow", "40");
    handler!({ payload: "runtime.hyperframesFfmpeg" });
    await screen.findByText("正在从本地部署 HyperFrames 视频编码器…");
    handler!({ payload: "runtime.hyperframesBrowser" });
    await screen.findByText("正在从本地部署 HyperFrames 浏览器…");
    expect(progress).toHaveAttribute("aria-valuenow", "50");
    handler!({ payload: "runtime.hyperframesBrowserCheck" });
    expect(await screen.findByText("正在验证本地 HyperFrames 浏览器能否启动")).toHaveClass("progress-activity");
    handler!({ payload: "runtime.environment" });
    await screen.findByText("正在设置命令入口和用户环境");
    expect(progress).toHaveAttribute("aria-valuenow", "60");
    expect(screen.queryByText(/下载完成/)).not.toBeInTheDocument();
    expect(api.offlinePayloadStage).not.toHaveBeenCalled();
  });

  it("keeps the live capability task when the next host snapshot repeats the same phase", async () => {
    let sendActivity!: (event: { payload: string }) => void;
    listenMock.mockImplementation((event, handler) => {
      if (event === "capability-pack://progress") sendActivity = handler as typeof sendActivity;
      return Promise.resolve(() => {});
    });
    api.getOperationSnapshot.mockResolvedValue({ id: "setup", kind: "install", phase: "finishing",
      progress: { source: "usb-host:capabilities", downloaded: 0, total: 0 }, paused: false,
      cancellable: false, interruptible: false });
    renderView();
    expect(await screen.findByText("正在准备本机能力包")).toBeVisible();
    sendActivity({ payload: "runtime.hyperframesBrowserCheck" });
    expect(await screen.findByText("正在验证本地 HyperFrames 浏览器能否启动")).toBeVisible();
    const reads = api.getOperationSnapshot.mock.calls.length;
    await waitFor(() => expect(api.getOperationSnapshot.mock.calls.length).toBeGreaterThan(reads), { timeout: 2500 });
    expect(screen.getByText("正在验证本地 HyperFrames 浏览器能否启动")).toBeVisible();
  });

  it("returns to a ready computer without initialization or catalog refresh", async () => {
    api.winStatus.mockResolvedValue({ installed: USB_PORTABLE_CODEX, status: "managed" });
    renderView();
    const button = await screen.findByRole("button", { name: "启动 Codex" });
    await waitFor(() => expect(button).toBeEnabled());
    await waitFor(() => expect(api.usbHostStatus).toHaveBeenCalled());
    api.usbHostStatus.mockClear();
    await userEvent.click(button);
    await waitFor(() => expect(api.winLaunch).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(button).toBeEnabled());
    expect(api.usbHostStatus).not.toHaveBeenCalled();
    expect(api.initializeUsbHost).not.toHaveBeenCalled();
    expect(api.installCapabilityPack).not.toHaveBeenCalled();
    expect(api.installAndLaunchCcswitch).not.toHaveBeenCalled();
    expect(api.mediaModelCatalog).not.toHaveBeenCalled();
  });

  it("keeps the program installed and does not launch after failed host initialization", async () => {
    api.winStatus.mockResolvedValue({ installed: USB_PORTABLE_CODEX, status: "managed" });
    api.winLaunch.mockRejectedValueOnce({ code: "usb_host_not_ready", message: "本机待初始化" });
    api.usbHostStatus.mockResolvedValue({ required: true, ready: false, accountReady: false,
      capabilitiesReady: true, conflict: false, message: "账号未就绪" });
    api.initializeUsbHost.mockRejectedValueOnce(new Error("account readback failed"));
    renderView();
    await userEvent.click(await screen.findByRole("button", { name: "启动 Codex" }));
    await screen.findByRole("button", { name: "启动 Codex" });
    expect(api.winLaunch).toHaveBeenCalledTimes(1);
    expect(api.offlinePayloadStage).not.toHaveBeenCalled();
    expect(api.initializeUsbHost).toHaveBeenCalledTimes(1);
  });

  it("uses the USB account on ordinary launch without a separate account choice", async () => {
    api.winStatus.mockResolvedValue({ installed: USB_PORTABLE_CODEX, status: "managed" });
    api.winLaunch.mockRejectedValueOnce({ code: "usb_host_not_ready", message: "本机待初始化" });
    api.usbHostStatus.mockResolvedValue({ required: true, ready: false, accountReady: false,
      capabilitiesReady: true, conflict: true, message: "现有账号不同" });
    renderView();
    await userEvent.click(await screen.findByRole("button", { name: "启动 Codex" }));
    await waitFor(() => expect(api.initializeUsbHost).toHaveBeenCalledWith(true));
    await waitFor(() => expect(api.winLaunch).toHaveBeenCalledTimes(2));
    expect(api.winInstallHistoricalRelease).not.toHaveBeenCalled();
  });

  it("completes capability and account setup during installation despite a different local account", async () => {
    const user = userEvent.setup();
    const ready = { required: true, ready: true, accountReady: true,
      capabilitiesReady: true, conflict: false, message: "本机已就绪" };
    const conflict = { ...ready, ready: false, accountReady: false,
      conflict: true, message: "启动时将自动使用当前 U 盘账号" };
    localStorage.setItem("codex-usb-ccswitch-injection-issue-v1", "launch-failed");
    api.usbHostStatus.mockResolvedValue(conflict);
    api.winInstallHistoricalRelease.mockImplementation(async () => {
      api.winStatus.mockResolvedValue({ status: "managed", installed: USB_PORTABLE_CODEX });
      return { success: true, message: "备份保留在 C:\\Recovery\\host-state" } as never;
    });
    const report = await api.installAndLaunchCcswitch();
    api.installAndLaunchCcswitch.mockClear();
    api.installAndLaunchCcswitch.mockImplementation(async () => {
      api.usbHostStatus.mockResolvedValue(ready);
      return report;
    });
    const view = renderView();
    await user.click(await screen.findByRole("button", { name: "一键安装" }));
    await screen.findByRole("button", { name: "启动 Codex" });
    expect(screen.queryByText(conflict.message)).not.toBeInTheDocument();
    expect(screen.queryByText(/能力包未能自动安装|CCSwitch 未能正常启动|媒体 MCP 已注册/)).not.toBeInTheDocument();
    expect(api.installCapabilityPack).toHaveBeenCalledTimes(1);
    expect(api.installCapabilityPack.mock.calls[0]?.[1]).toBe(true);
    expect(api.installAndLaunchCcswitch).toHaveBeenCalledTimes(1);
    expect(api.mediaModelCatalog).toHaveBeenCalledTimes(1);
    expect(api.initializeUsbHost).not.toHaveBeenCalled();
    expect(api.winLaunch).not.toHaveBeenCalled();
    expect(api.winInstallHistoricalRelease).toHaveBeenCalledTimes(1);
    expect(localStorage.getItem("codex-usb-ccswitch-injection-issue-v1")).toBeNull();
    expect(screen.queryByText(/API Key 自动配置未完成|能力包自动安装失败|能力包未能自动安装/)).not.toBeInTheDocument();
    await user.click(screen.getByText("高级功能"));
    await user.click(screen.getByText("安装／修复详情与备份位置"));
    expect(screen.getByText(/备份保留在 C:/)).toBeVisible();

    view.unmount();
    renderView();
    await screen.findByRole("button", { name: "启动 Codex" });
    expect(screen.queryByText(/API Key 自动配置未完成/)).not.toBeInTheDocument();
    expect(api.initializeUsbHost).not.toHaveBeenCalled();
  });

  it("retains the old account failure and does not launch when automatic initialization fails", async () => {
    localStorage.setItem("codex-usb-ccswitch-injection-issue-v1", "launch-failed");
    api.winStatus.mockResolvedValue({ installed: USB_PORTABLE_CODEX, status: "managed" });
    api.winLaunch.mockRejectedValueOnce({ code: "usb_host_not_ready", message: "本机待初始化" });
    api.usbHostStatus.mockResolvedValue({ required: true, ready: false, accountReady: false,
      capabilitiesReady: false, conflict: true, message: "现有账号不同" });
    api.initializeUsbHost.mockRejectedValueOnce(new Error("fixture initialization failed"));
    renderView();
    await userEvent.click(await screen.findByRole("button", { name: "启动 Codex" }));
    await screen.findByRole("alert");
    await userEvent.click(screen.getByRole("button", { name: "查看详情" }));
    expect(screen.getByText(/fixture initialization failed/)).toBeVisible();
    expect(localStorage.getItem("codex-usb-ccswitch-injection-issue-v1")).toBe("launch-failed");
    expect(api.winLaunch).toHaveBeenCalledTimes(1);
    expect(api.winInstallHistoricalRelease).not.toHaveBeenCalled();
    expect(api.initializeUsbHost).toHaveBeenCalledExactlyOnceWith(true);
  });

  it.each([false, true])("finishes independent setup and retains capability errors when final status lookup fails=%s", async (statusFails) => {
    const user = userEvent.setup();
    api.mediaModelCatalog.mockRejectedValue(new Error("fixture catalog unavailable"));
    api.installCapabilityPack.mockImplementationOnce(async () => {
      if (statusFails) api.usbHostStatus.mockRejectedValue(new Error("fixture final status unavailable"));
      else api.usbHostStatus.mockResolvedValue({ required: true, ready: false, accountReady: true,
        capabilitiesReady: false, conflict: false, message: "核心能力尚未准备完成" });
      throw { code: "engine_error", message: "fixture media self-check failure" };
    });
    api.winInstallHistoricalRelease.mockImplementation(async () => {
      api.winStatus.mockResolvedValue({ status: "managed", installed: USB_PORTABLE_CODEX });
      return { success: true, message: "fixture program installed" } as never;
    });
    renderView();
    await user.click(await screen.findByRole("button", { name: "一键安装" }));
    await screen.findByRole("button", { name: "启动 Codex" });
    expect(api.installAndLaunchCcswitch).toHaveBeenCalledTimes(1);
    expect(screen.queryByText(/媒体 MCP 已注册/)).not.toBeInTheDocument();
    await user.click(screen.getByText("高级功能"));
    await user.click(screen.getByText("安装／修复详情与备份位置"));
    expect(screen.getByText(/能力包自动安装失败：fixture media self-check failure/)).toBeVisible();
    expect(screen.queryByText(/\[object Object\]/)).not.toBeInTheDocument();
    expect(api.winLaunch).not.toHaveBeenCalled();
  });

  it.each([false, true])("clears a capability failure after initialization even when the window launch fails=%s", async (launchFails) => {
    const user = userEvent.setup();
    api.winLaunch.mockRejectedValueOnce({ code: "usb_host_not_ready", message: "本机待初始化" });
    if (launchFails) api.winLaunch.mockRejectedValueOnce(new Error("fixture window launch failed"));
    api.usbHostStatus.mockResolvedValue({ required: true, ready: false, accountReady: true,
      capabilitiesReady: false, conflict: false, message: "核心能力尚未准备完成" });
    api.installCapabilityPack.mockRejectedValueOnce(new Error("fixture capability failure"));
    api.winInstallHistoricalRelease.mockImplementation(async () => {
      api.winStatus.mockResolvedValue({ status: "managed", installed: USB_PORTABLE_CODEX });
      return { success: true, message: "备份保留在 C:\\Recovery\\capability-state" } as never;
    });
    renderView();
    await user.click(await screen.findByRole("button", { name: "一键安装" }));
    await screen.findByRole("button", { name: "启动 Codex" });
    await waitFor(() => expect(api.installAndLaunchCcswitch).toHaveBeenCalledTimes(1));
    await user.click(screen.getByText("高级功能"));
    await user.click(screen.getByText("安装／修复详情与备份位置"));
    expect(screen.getByText(/能力包自动安装失败：fixture capability failure/)).toBeVisible();
    await user.click(screen.getByRole("button", { name: "启动 Codex" }));
    await waitFor(() => expect(api.winLaunch).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(screen.getByRole("button", { name: "启动 Codex" })).toBeEnabled());
    expect(screen.queryByText(/fixture capability failure|能力包未能自动安装/)).not.toBeInTheDocument();
    expect(screen.getByText(/备份保留在 C:/)).toBeInTheDocument();
    expect(api.initializeUsbHost).toHaveBeenCalledExactlyOnceWith(true);
    expect(api.winInstallHistoricalRelease).toHaveBeenCalledTimes(1);
  });

  it("clears a stale account failure after reattaching to completed initialization without resubmitting", async () => {
    localStorage.setItem("codex-usb-ccswitch-injection-issue-v1", "launch-failed");
    api.winStatus.mockResolvedValue({ installed: USB_PORTABLE_CODEX, status: "managed" });
    api.getOperationSnapshot.mockResolvedValueOnce({ id: "host-op", kind: "install", phase: "finishing",
      progress: { source: "usb-host:account", downloaded: 0, total: 0, phase: "finishing" },
      paused: false, cancellable: false, interruptible: false }).mockResolvedValue(null);
    renderView();
    await waitFor(() => expect(localStorage.getItem("codex-usb-ccswitch-injection-issue-v1")).toBeNull(), { timeout: 3000 });
    expect(api.initializeUsbHost).not.toHaveBeenCalled();
    expect(api.winLaunch).not.toHaveBeenCalled();
    expect(screen.queryByText(/API Key 自动配置未完成/)).not.toBeInTheDocument();
  });

  it("reattaches to host setup after reload without submitting it again", async () => {
    api.winStatus.mockResolvedValue({ installed: USB_PORTABLE_CODEX, status: "managed" });
    api.getOperationSnapshot.mockResolvedValue({ id: "host-op", kind: "install", phase: "finishing",
      progress: { source: "usb-host:account", downloaded: 0, total: 0, phase: "finishing" },
      paused: false, cancellable: false, interruptible: false });
    renderView();
    await screen.findByText("正在配置本机账号");
    expect(api.initializeUsbHost).not.toHaveBeenCalled();
    expect(api.winLaunch).not.toHaveBeenCalled();
  });

  it("blocks an external portable Codex install without an adoption action", async () => {
    api.winStatus.mockResolvedValue({
        status: "external",
        installed: {
          path: "C:\\Users\\test\\AppData\\Local\\Programs\\Codex",
          version: "26.500.1",
          arch: "x64",
          source: "portable",
          packageFamilyName: "OpenAI.Codex_2p2nqsd0c76g0",
        },
      });
    renderView();
    await waitFor(() => expect(screen.getByRole("status")).toHaveTextContent(/其他来源已安装的 Codex/));
    expect(screen.queryByRole("button", { name: "开始管理" })).not.toBeInTheDocument();
    expect(api.winAdopt).not.toHaveBeenCalled();
  });

});
