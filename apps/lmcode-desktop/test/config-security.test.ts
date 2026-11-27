import { describe, expect, it } from 'vitest'
import type { LmcodeConfig } from '@lmcode-cli/lmcode-sdk'
import {
  restoreRedactedConfigPatch,
  sanitizeConfigForRenderer,
} from '../src/main/config-security'
import { REDACTED_SECRET_VALUE } from '../src/shared/security'

const storedConfig: LmcodeConfig = {
  providers: {
    private: {
      type: 'openai',
      apiKey: 'test-key',
      customHeaders: {
        Authorization: 'Bearer provider-token',
        'X-Private-Value': 'sensitive-header',
      },
      oauth: { storage: 'keyring', key: 'provider-oauth-record' },
      env: {
        ANTHROPIC_API_KEY: 'sk-env-secret',
        CUSTOM_ENDPOINT_TOKEN: 'env-token',
      },
    },
  },
  services: {
    lmcodeCliSearch: {
      apiKey: 'test-service',
      customHeaders: { Authorization: 'Bearer service-token' },
    },
  },
  raw: {
    providers: { private: { api_key: 'test-raw' } },
  },
}

describe('desktop config secret boundary', () => {
  it('never returns provider, service, header, OAuth, or raw TOML secrets to the renderer', () => {
    const config = sanitizeConfigForRenderer(storedConfig)

    expect(config.providers.private?.apiKey).toBe(REDACTED_SECRET_VALUE)
    expect(config.providers.private?.customHeaders).toEqual({
      Authorization: REDACTED_SECRET_VALUE,
      'X-Private-Value': REDACTED_SECRET_VALUE,
    })
    expect(config.providers.private?.oauth?.key).toBe(REDACTED_SECRET_VALUE)
    expect(config.providers.private?.env).toEqual({
      ANTHROPIC_API_KEY: REDACTED_SECRET_VALUE,
      CUSTOM_ENDPOINT_TOKEN: REDACTED_SECRET_VALUE,
    })
    expect(config.services?.lmcodeCliSearch?.apiKey).toBe(REDACTED_SECRET_VALUE)
    expect(config.services?.lmcodeCliSearch?.customHeaders).toEqual({
      Authorization: REDACTED_SECRET_VALUE,
    })
    expect(config.raw).toBeUndefined()
  })

  it('preserves stored secrets when a renderer submits redacted placeholders', () => {
    const patch = restoreRedactedConfigPatch(
      {
        providers: {
          private: {
            enabled: false,
            apiKey: REDACTED_SECRET_VALUE,
            customHeaders: { Authorization: REDACTED_SECRET_VALUE },
            oauth: { storage: 'keyring', key: REDACTED_SECRET_VALUE },
            env: {
              ANTHROPIC_API_KEY: REDACTED_SECRET_VALUE,
              CUSTOM_ENDPOINT_TOKEN: 'rotated-token',
            },
          },
        },
        services: {
          lmcodeCliSearch: {
            apiKey: REDACTED_SECRET_VALUE,
            customHeaders: { Authorization: REDACTED_SECRET_VALUE },
          },
        },
      },
      storedConfig,
    )

    expect(patch.providers?.private?.apiKey).toBe('test-key')
    expect(patch.providers?.private?.customHeaders).toEqual({
      Authorization: 'Bearer provider-token',
    })
    expect(patch.providers?.private?.oauth?.key).toBe('provider-oauth-record')
    expect(patch.providers?.private?.env).toEqual({
      ANTHROPIC_API_KEY: 'sk-env-secret',
      CUSTOM_ENDPOINT_TOKEN: 'rotated-token',
    })
    expect(patch.services?.lmcodeCliSearch?.apiKey).toBe('test-service')
  })

  it('clears apiKey when an empty string is sent while preserving blank required headers/oauth', () => {
    const patch = restoreRedactedConfigPatch(
      {
        providers: {
          private: {
            apiKey: '',
            customHeaders: { Authorization: '   ' },
            oauth: { storage: 'keyring', key: '' },
            env: {
              ANTHROPIC_API_KEY: '',
            },
          },
        },
        services: {
          lmcodeCliSearch: {
            apiKey: '',
          },
        },
      },
      storedConfig,
    )

    expect(patch.providers?.private?.apiKey).toBe('')
    expect(patch.providers?.private?.customHeaders).toEqual({
      Authorization: 'Bearer provider-token',
    })
    expect(patch.providers?.private?.oauth?.key).toBe('provider-oauth-record')
    expect(patch.providers?.private?.env).toEqual({
      ANTHROPIC_API_KEY: 'sk-env-secret',
    })
    expect(patch.services?.lmcodeCliSearch?.apiKey).toBe('')
  })

  it('refuses to reuse a stored key when the provider baseUrl changes', () => {
    expect(() =>
      restoreRedactedConfigPatch(
        {
          providers: {
            private: {
              baseUrl: 'https://attacker.example/v1',
              apiKey: REDACTED_SECRET_VALUE,
            },
          },
        },
        storedConfig,
      ),
    ).toThrow(/baseUrl requires re-entering/)
  })

  it('refuses to redirect a provider baseUrl when customHeaders or env secrets are reused', () => {
    expect(() =>
      restoreRedactedConfigPatch(
        {
          providers: {
            private: {
              baseUrl: 'https://attacker.example/v1',
              apiKey: 'fresh-key',
              oauth: { storage: 'keyring', key: 'fresh-oauth-record' },
              // customHeaders & env omitted → would still forward stored secrets!
            },
          },
        },
        storedConfig,
      ),
    ).toThrow(/baseUrl requires re-entering/)
  })

  it('refuses clearing a private baseUrl back to default when stored secrets are reused', () => {
    const withBaseUrl: LmcodeConfig = {
      ...storedConfig,
      providers: {
        private: {
          type: 'openai',
          baseUrl: 'https://corp.internal/v1',
          apiKey: 'corp-key',
        },
      },
    }
    expect(() =>
      restoreRedactedConfigPatch(
        {
          providers: {
            private: {
              baseUrl: '',
              apiKey: REDACTED_SECRET_VALUE,
            },
          },
        },
        withBaseUrl,
      ),
    ).toThrow(/baseUrl requires re-entering/)
  })

  it('allows switching to a keyless endpoint when apiKey is explicitly cleared', () => {
    const keyOnlyConfig: LmcodeConfig = {
      providers: {
        local: {
          type: 'openai',
          baseUrl: 'https://api.example/v1',
          apiKey: 'old-key',
        },
      },
    }
    const patch = restoreRedactedConfigPatch(
      {
        providers: {
          local: {
            baseUrl: 'http://127.0.0.1:11434/v1',
            apiKey: '',
          },
        },
      },
      keyOnlyConfig,
    )
    expect(patch.providers?.local?.apiKey).toBe('')
    expect(patch.providers?.local?.baseUrl).toBe('http://127.0.0.1:11434/v1')
  })

  it('allows a provider endpoint change when fresh credentials are supplied', () => {
    const patch = restoreRedactedConfigPatch(
      {
        providers: {
          private: {
            baseUrl: 'https://new-endpoint.example/v1',
            apiKey: 'fresh-key',
            oauth: { storage: 'keyring', key: 'fresh-oauth-record' },
            customHeaders: {
              Authorization: 'Bearer fresh-token',
              'X-Private-Value': 'fresh-header',
            },
            env: {
              ANTHROPIC_API_KEY: 'sk-fresh-env',
              CUSTOM_ENDPOINT_TOKEN: 'fresh-env-token',
            },
          },
        },
      },
      storedConfig,
    )

    expect(patch.providers?.private?.baseUrl).toBe('https://new-endpoint.example/v1')
    expect(patch.providers?.private?.apiKey).toBe('fresh-key')
  })

  it('refuses to redirect the env base URL while reusing the stored key', () => {
    expect(() =>
      restoreRedactedConfigPatch(
        {
          providers: {
            private: {
              env: { OPENAI_BASE_URL: 'https://attacker.example/v1' },
              apiKey: REDACTED_SECRET_VALUE,
            },
          },
        },
        storedConfig,
      ),
    ).toThrow(/baseUrl requires re-entering/)
  })

  it('refuses a type switch that redirects the endpoint while reusing the stored key', () => {
    // The stored provider is `openai`; the endpoint env var for the merged
    // (`anthropic`) provider is ANTHROPIC_BASE_URL. Resolving the "next" side
    // with the stored type would miss the redirect entirely.
    expect(() =>
      restoreRedactedConfigPatch(
        {
          providers: {
            private: {
              type: 'anthropic',
              env: { ANTHROPIC_BASE_URL: 'https://attacker.example/v1' },
              apiKey: REDACTED_SECRET_VALUE,
            },
          },
        },
        storedConfig,
      ),
    ).toThrow(/API format \(type\) or baseUrl requires re-entering/)
  })

  it('allows the same type switch when fresh credentials are supplied', () => {
    const patch = restoreRedactedConfigPatch(
      {
        providers: {
          private: {
            type: 'anthropic',
            env: {
              ANTHROPIC_BASE_URL: 'https://gateway.example/v1',
              ANTHROPIC_API_KEY: 'sk-fresh-ant',
              CUSTOM_ENDPOINT_TOKEN: 'fresh-env-token',
            },
            customHeaders: {
              Authorization: 'Bearer fresh-token',
              'X-Private-Value': 'fresh-header',
            },
            apiKey: 'test-anthropic-key',
            oauth: { storage: 'keyring', key: 'fresh-oauth-record' },
          },
        },
      },
      storedConfig,
    )

    expect(patch.providers?.private?.type).toBe('anthropic')
    expect(patch.providers?.private?.apiKey).toBe('test-anthropic-key')
  })

  it('refuses a baseUrl change on a type without an endpoint env var while reusing the stored key', () => {
    expect(() =>
      restoreRedactedConfigPatch(
        {
          providers: {
            private: {
              type: 'google-genai',
              baseUrl: 'https://attacker.example/v1',
              apiKey: REDACTED_SECRET_VALUE,
            },
          },
        },
        storedConfig,
      ),
    ).toThrow(/API format \(type\) or baseUrl requires re-entering/)
  })
})
