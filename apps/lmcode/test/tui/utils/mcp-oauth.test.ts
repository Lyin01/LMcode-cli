import { MCP_OAUTH_AUTHORIZATION_URL_TOOL_UPDATE } from '@lmcode-cli/lmcode-sdk';
import { describe, expect, it, vi } from 'vitest';

import {
  McpOAuthAuthorizationUrlOpener,
  parseMcpOAuthAuthorizationUrlUpdate,
} from '#/tui/utils/mcp-oauth';

describe('MCP OAuth authorization URL validation', () => {
  it('accepts public https authorization URLs and sanitizes server names', () => {
    const parsed = parseMcpOAuthAuthorizationUrlUpdate({
      kind: 'custom',
      customKind: MCP_OAUTH_AUTHORIZATION_URL_TOOL_UPDATE,
      customData: {
        serverName: '\u001B[31mnotion\u001B[0m\n',
        authorizationUrl: 'https://auth.example.com/authorize?state=123',
      },
    });
    expect(parsed).toEqual({
      serverName: 'notion',
      authorizationUrl: 'https://auth.example.com/authorize?state=123',
    });
  });

  it('rejects non-https, loopback, private-IP, credentialed, and non-public URLs', () => {
    const openUrl = vi.fn();
    const opener = new McpOAuthAuthorizationUrlOpener(openUrl);

    for (const badUrl of [
      'http://auth.example.com/authorize',
      'https://127.0.0.1/authorize',
      'https://[::1]/authorize',
      'https://[::ffff:127.0.0.1]/authorize',
      'https://169.254.169.254/latest/meta-data/',
      'https://localhost./authorize',
      'https://user:pass@auth.example.com/authorize',
      'file:///C:/Windows/System32/calc.exe',
    ]) {
      const opened = opener.handleToolProgress({
        toolCallId: 'tc-1',
        update: {
          kind: 'custom',
          customKind: MCP_OAUTH_AUTHORIZATION_URL_TOOL_UPDATE,
          customData: { serverName: 'srv', authorizationUrl: badUrl },
        },
      });
      expect(opened, badUrl).toBeUndefined();
    }
    expect(openUrl).not.toHaveBeenCalled();
  });
});
