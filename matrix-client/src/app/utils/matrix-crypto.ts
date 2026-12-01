import { CryptoApi } from 'matrix-js-sdk/lib/crypto-api';

// mitch.pro: every device is treated as verified, so Cinny never shows
// "unverified device" warnings or verification prompts. Keys move between a
// user's devices through the site's own backup/transfer flow instead
// (docs/matrix-e2ee.md). Upstream returns
// `(await api.getDeviceVerificationStatus(userId, deviceId))?.crossSigningVerified ?? null`.
export const verifiedDevice = async (
  api: CryptoApi,
  userId: string,
  deviceId: string
): Promise<boolean | null> => {
  // Parameters kept so call sites match upstream.
  // eslint-disable-next-line no-void
  void [api, userId, deviceId];
  return true;
};
