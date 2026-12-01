// mitch.pro: always report WebRTC as available so the call button is never
// hidden by feature detection; calls run through the site's own voice client
// in public/element-call.
export const webRTCSupported = () => true;
