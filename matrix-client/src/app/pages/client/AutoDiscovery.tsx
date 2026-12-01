import React, { ReactNode, useCallback, useMemo } from 'react';
import { AutoDiscoveryInfoProvider } from '../../hooks/useAutoDiscoveryInfo';
import { AsyncStatus, useAsyncCallbackValue } from '../../hooks/useAsyncCallback';
import { autoDiscovery, AutoDiscoveryInfo } from '../../cs-api';
import { getMxIdServer } from '../../utils/matrix';

type AutoDiscoveryProps = {
  userId: string;
  baseUrl: string;
  children: ReactNode;
};
export function AutoDiscovery({ userId, baseUrl, children }: AutoDiscoveryProps) {
  const [state] = useAsyncCallbackValue(
    useCallback(async () => {
      const server = getMxIdServer(userId);
      return autoDiscovery(fetch, server ?? userId);
    }, [userId])
  );

  const [, info] = state.status === AsyncStatus.Success ? state.data : [];

  const fallback: AutoDiscoveryInfo = useMemo(
    () => ({
      'm.homeserver': {
        base_url: baseUrl,
      },
      // mitch.pro: the homeserver proxies LiveKit at /livekit.
      'org.matrix.msc4143.rtc_foci': [
        { type: 'livekit', livekit_service_url: `${baseUrl}/livekit` },
      ],
    }),
    [baseUrl]
  );

  // mitch.pro: Cinny only shows the call button when discovery has an
  // rtc_foci entry. If the browser's well-known fetch failed or 404'd (as on
  // filtered school Chromebooks), keep the /livekit focus from the fallback.
  const value: AutoDiscoveryInfo = useMemo(() => {
    const discovered = info ?? fallback;
    return Array.isArray(discovered['org.matrix.msc4143.rtc_foci'])
      ? discovered
      : { ...discovered, 'org.matrix.msc4143.rtc_foci': fallback['org.matrix.msc4143.rtc_foci'] };
  }, [info, fallback]);

  return <AutoDiscoveryInfoProvider value={value}>{children}</AutoDiscoveryInfoProvider>;
}
