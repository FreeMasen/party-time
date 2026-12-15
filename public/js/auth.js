const base_url = `${location.protocol}//${location.host}`;
/**
 * @param params {URLSearchParams}
 * @returns {string}
 */
const lookup_from_url = (params = new URLSearchParams(location.search)) => (params).get("token");
/**
 * @returns {string}
 */
const lookup_from_local_storage = () => localStorage.getItem("token");
/**
 * @param params {URLSearchParams}
 * @returns {string}
 */
const lookup_token = (params) => lookup_from_local_storage() || lookup_from_url(params);

export const auth = async () => {
    let params = new URLSearchParams(location.search);
    let token = lookup_token(params);
    if (!token) {
        location = `${base_url}/not-found.html`
    } else {
        localStorage.setItem("token", token);
        await fetch("/auth", {
            headers: {
                "authorization": `Bearer ${token}`,
            }
        });
        let target = params.get("target");
        if (!!target) {
            location = `${base_url}/${target}`;
        }
    }
}
