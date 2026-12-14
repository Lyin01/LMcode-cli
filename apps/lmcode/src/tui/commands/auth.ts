import {
  applyCatalogProvider,
  catalogBaseUrl,
  catalogModelToAlias,
  catalogProviderModels,
  fetchCatalog,
  inferWireType,
  loadBuiltInCatalog,
  loadCatalogCache,
  resolveLmcodeHome,
  saveCatalogCache,
  type Catalog,
  type CatalogModel,
} from '@lmcode-cli/lmcode-sdk';

import { BUILT_IN_CATALOG_JSON } from '../../built-in-catalog';
import type { ChoiceOption } from '../components/dialogs/choice-picker';

import { resolveConnectCatalogRequest } from '../utils/connect-catalog';
import { formatErrorMessage } from '../utils/event-payload';
import {
  promptApiKey,
  promptCatalogProviderSelection,
  promptLogoutProviderSelection,
  promptModelSelectionForCatalog,
  promptThinkingMode,
  promptTextInput,
  promptWireType,
} from './prompts';
import type { SlashCommandHost } from './dispatch';

// ---------------------------------------------------------------------------
// Auth: logout / connect
// ---------------------------------------------------------------------------

export async function handleConnectCommand(host: SlashCommandHost, args: string): Promise<void> {
  const { url, diy } = resolveConnectCatalogRequest(args);

  if (diy) {
    await handleDiyConfig(host);
    return;
  }

  let catalog: Catalog | undefined;
  const controller = new AbortController();
  const cancel = (): void => {
    controller.abort();
  };
  host.cancelInFlight = cancel;

  const spinner = host.showProgressSpinner(`正在拉取最新模型目录...`);
  try {
    catalog = await fetchCatalog(url, controller.signal);
    spinner.stop({ ok: true, label: 'Catalog loaded.' });
    saveCatalogCache(catalog, resolveLmcodeHome());
  } catch (error) {
    if (controller.signal.aborted) {
      spinner.stop({ ok: false, label: 'Aborted.' });
    } else {
      // Remote failed — try cache, then built-in
      const lmcodeHome = resolveLmcodeHome();
      const cached = loadCatalogCache(lmcodeHome);
      if (cached !== undefined) {
        spinner.stop({ ok: true, label: 'Using cached catalog (offline mode).' });
        catalog = cached;
      } else {
        const fallback = loadBuiltInCatalog(BUILT_IN_CATALOG_JSON);
        if (fallback !== undefined) {
          spinner.stop({ ok: true, label: 'Using built-in catalog (offline mode).' });
          catalog = fallback;
        } else {
          spinner.stop({ ok: false, label: 'Failed to load catalog.' });
          host.showError(`Failed to fetch catalog: ${formatErrorMessage(error)}`);
        }
      }
    }
  } finally {
    if (host.cancelInFlight === cancel) host.cancelInFlight = undefined;
  }

  if (catalog === undefined) return;

  const providerId = await promptCatalogProviderSelection(host, catalog);
  if (providerId === undefined) return;
  const entry = catalog[providerId];
  if (entry === undefined) return;

  const models = catalogProviderModels(entry);
  if (models.length === 0) {
    host.showError(`Provider "${providerId}" has no usable models in this catalog.`);
    return;
  }

  const selection = await promptModelSelectionForCatalog(host, providerId, models);
  if (selection === undefined) return;

  const apiKey = await promptApiKey(host, entry.name ?? providerId);
  if (apiKey === undefined) return;

  const wire = inferWireType(entry);
  if (wire === undefined) return;
  const baseUrl = catalogBaseUrl(entry, wire);

  const config = structuredClone(await host.harness.getConfig());
  if (config.models !== undefined) {
    for (const [alias, modelCfg] of Object.entries(config.models)) {
      if (modelCfg.provider === providerId) {
        delete config.models[alias];
      }
    }
  }
  applyCatalogProvider(config, {
    providerId,
    wire,
    baseUrl,
    apiKey,
    models,
    selectedModelId: selection.model.id,
    thinking: selection.thinking,
  });

  await host.harness.setConfig({
    providers: config.providers,
    models: config.models,
    defaultModel: config.defaultModel,
    defaultThinking: config.defaultThinking,
  });

  await host.authFlow.refreshConfigAfterLogin();
  host.showStatus(`Connected: ${entry.name ?? providerId} · ${selection.model.id}`);
}

export async function handleLogoutCommand(host: SlashCommandHost): Promise<void> {
  const config = await host.harness.getConfig();
  const providerIds = Object.keys(config.providers ?? {}).toSorted();

  if (providerIds.length === 0) {
    host.showStatus('没有已配置的模型商。');
    return;
  }

  const options: ChoiceOption[] = [];
  for (const id of providerIds) {
    const baseUrl = config.providers[id]?.baseUrl;
    options.push({
      value: id,
      label: id,
      description: typeof baseUrl === 'string' && baseUrl.length > 0 ? baseUrl : undefined,
    });
  }

  const currentModel = host.state.appState.model.trim();
  const currentProvider = host.state.appState.availableModels[currentModel]?.provider;

  const target = await promptLogoutProviderSelection(host, options, currentProvider);
  if (target === undefined) return;

  await host.harness.removeProvider(target);

  if (target === currentProvider) {
    await host.authFlow.refreshConfigAfterLogout();
    await host.authFlow.clearActiveSessionAfterLogout();
  } else {
    const updated = await host.harness.getConfig({ reload: true });
    host.setAppState({
      availableModels: updated.models ?? {},
      availableProviders: updated.providers ?? {},
    });
  }
  host.showStatus(`已删除模型商: ${target}.`);
}

// ── /config diy — manual provider setup ────────────────────────────────

async function handleDiyConfig(host: SlashCommandHost): Promise<void> {
  // Step 1 — wire type
  const wire = await promptWireType(host);
  if (wire === undefined) return;

  // Step 2 — base URL
  const rawBaseUrl = await promptTextInput(host, '输入服务商 API 地址', {
    subtitle: '例如 https://api.deepseek.com（可粘贴）',
  });
  if (rawBaseUrl === undefined) return;
  const baseUrl = rawBaseUrl.trim();
  if (!isValidHttpBaseUrl(baseUrl)) {
    host.showError('API 地址无效：请输入以 http:// 或 https:// 开头的完整 URL。');
    return;
  }

  // Step 3 — API key (plain-text so users can paste)
  const apiKey = await promptTextInput(host, '输入 API Key', {
    subtitle: '密钥保存到 ~/.lmcode/config.toml（可粘贴，Esc 取消）',
  });
  if (apiKey === undefined) return;

  // Step 4 — model ID
  const rawModelId = await promptTextInput(host, '输入模型型号', {
    subtitle: '例如 deepseek-v4-flash',
  });
  if (rawModelId === undefined) return;
  const modelId = rawModelId.trim();
  if (modelId.length === 0) {
    host.showError('模型型号不能为空。');
    return;
  }

  // Step 5 — max context tokens
  const maxContextStr = await promptTextInput(host, '输入模型最大上下文长度 (tokens)', {
    subtitle: '默认 131072，DeepSeek V4 填 1000000',
    placeholder: '131072',
  });
  if (maxContextStr === undefined) return;
  const trimmedContext = maxContextStr.trim();
  let maxContextTokens = 131_072;
  if (trimmedContext.length > 0) {
    if (!/^\d+$/.test(trimmedContext)) {
      host.showError('最大上下文长度必须是正整数。');
      return;
    }
    const parsed = Number(trimmedContext);
    if (!Number.isSafeInteger(parsed) || parsed <= 0) {
      host.showError('最大上下文长度必须是正整数。');
      return;
    }
    maxContextTokens = parsed;
  }

  // Step 6 — thinking mode
  const thinking = await promptThinkingMode(host);
  if (thinking === undefined) return;

  // Build a provider ID from the model name
  const providerId = `custom-${modelId.replace(/[^A-Za-z0-9._-]/g, '-')}`;

  // Build a minimal catalog model entry
  const catalogModel: CatalogModel = {
    id: modelId,
    name: modelId,
    capability: {
      max_context_tokens: maxContextTokens,
      image_in: false,
      video_in: false,
      audio_in: false,
      thinking,
      tool_use: true,
    },
    reasoningKey: wire === 'anthropic' ? 'thinking' : undefined,
    maxOutputSize: wire === 'anthropic' ? 32_000 : undefined,
  };

  // Apply to cloned config atomically — never delete an existing provider before setConfig succeeds.
  const config = structuredClone(await host.harness.getConfig());
  config.providers[providerId] = {
    type: wire as 'openai' | 'anthropic',
    baseUrl,
    apiKey,
  };

  const models = config.models ?? {};
  for (const [alias, modelCfg] of Object.entries(models)) {
    if (modelCfg.provider === providerId) {
      delete models[alias];
    }
  }
  models[`${providerId}/${modelId}`] = catalogModelToAlias(providerId, catalogModel);
  config.models = models;
  config.defaultModel = `${providerId}/${modelId}`;
  config.defaultThinking = thinking;

  await host.harness.setConfig({
    providers: config.providers,
    models: config.models,
    defaultModel: config.defaultModel,
    defaultThinking: config.defaultThinking,
  });

  await host.authFlow.refreshConfigAfterLogin();
  host.showStatus(`已连接: ${providerId} · ${modelId} (${wire})`);
}

function isValidHttpBaseUrl(value: string): boolean {
  try {
    const parsed = new URL(value);
    return parsed.protocol === 'http:' || parsed.protocol === 'https:';
  } catch {
    return false;
  }
}
